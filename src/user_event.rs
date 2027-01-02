//! live trading・paper trading・backtest で共通して扱うユーザーイベント型。
//!
//! live trading では [`BitbankPrivateEvent`] の現物注文・約定・残高通知を変換し、
//! paper trading・backtest では [`crate::paper_execution::PaperExecutionEngine`] の
//! 注文受付・約定・取消・残高変化から同等のイベントを生成する。

use crate::{
    bitbank_private_stream::{BitbankAssetUpdate, BitbankPrivateEvent, BitbankSpotOrderUpdate},
    bitbank_structs::BitbankTradeHistoryDatum,
    book_units::{Amount, NumericError, Price, Quantity},
    order_domain::{BalanceSnapshot, OpenOrder, OrderId, OrderSide, OrderType, ParseOrderError},
};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::{fmt, str::FromStr};

/// 注文の状態。bitbank の注文ステータスに対応する。
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Clone, Copy, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    /// 未発動（逆指値など）。
    Inactive,
    /// 未約定。
    Unfilled,
    /// 一部約定。
    PartiallyFilled,
    /// 全約定。
    FullyFilled,
    /// 未約定のまま取消済み。
    CanceledUnfilled,
    /// 一部約定の後に取消済み。
    CanceledPartiallyFilled,
}

impl OrderStatus {
    /// bitbank API と同じ文字列表現を返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "INACTIVE",
            Self::Unfilled => "UNFILLED",
            Self::PartiallyFilled => "PARTIALLY_FILLED",
            Self::FullyFilled => "FULLY_FILLED",
            Self::CanceledUnfilled => "CANCELED_UNFILLED",
            Self::CanceledPartiallyFilled => "CANCELED_PARTIALLY_FILLED",
        }
    }

    /// 未約定残数量を持ち得る未完了の注文状態かどうかを返す。
    pub fn is_open(self) -> bool {
        matches!(
            self,
            Self::Inactive | Self::Unfilled | Self::PartiallyFilled
        )
    }

    /// 全約定または取消により終端状態へ到達しているかどうかを返す。
    pub fn is_terminal(self) -> bool {
        !self.is_open()
    }
}

impl fmt::Display for OrderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OrderStatus {
    type Err = UserEventConversionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "INACTIVE" => Ok(Self::Inactive),
            "UNFILLED" => Ok(Self::Unfilled),
            "PARTIALLY_FILLED" => Ok(Self::PartiallyFilled),
            "FULLY_FILLED" => Ok(Self::FullyFilled),
            "CANCELED_UNFILLED" => Ok(Self::CanceledUnfilled),
            "CANCELED_PARTIALLY_FILLED" => Ok(Self::CanceledPartiallyFilled),
            _ => Err(UserEventConversionError::UnknownOrderStatus),
        }
    }
}

/// 約定における流動性区分（maker / taker）。
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Clone, Copy, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradeLiquidity {
    /// 板へ流動性を供給した約定。
    Maker,
    /// 既存の板を消費した約定。
    Taker,
}

impl TradeLiquidity {
    /// bitbank API と同じ文字列表現を返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Maker => "maker",
            Self::Taker => "taker",
        }
    }
}

impl fmt::Display for TradeLiquidity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TradeLiquidity {
    type Err = UserEventConversionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "maker" => Ok(Self::Maker),
            "taker" => Ok(Self::Taker),
            _ => Err(UserEventConversionError::UnknownLiquidity),
        }
    }
}

/// 自分の注文の新規受付または状態更新。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserOrderUpdate {
    /// 注文ID。
    pub order_id: OrderId,
    /// 通貨ペア。
    pub pair: String,
    /// 売買方向。
    pub side: OrderSide,
    /// 注文種別。
    pub order_type: OrderType,
    /// 注文ステータス。
    pub status: OrderStatus,
    /// 発注時の数量。成行買い注文などでは `None` になることがある。
    pub start_amount: Option<Quantity>,
    /// 未約定数量。全約定時などに `None` になることがある。
    pub remaining_amount: Option<Quantity>,
    /// 約定済み数量。
    pub executed_amount: Quantity,
    /// 注文価格。成行注文などでは `None`。
    pub price: Option<Price>,
    /// 平均約定価格。未約定時は `0`。
    pub average_price: Price,
    /// トリガー価格。
    pub trigger_price: Option<Price>,
    /// 指値注文の Post Only 指定。
    pub post_only: Option<bool>,
    /// ユーザーがキャンセルできる注文かどうか。
    pub user_cancelable: bool,
    /// 発注時刻（取引所 Unix ミリ秒）。
    pub ordered_at: i64,
    /// 約定時刻（取引所 Unix ミリ秒）。
    pub executed_at: Option<i64>,
    /// 取消時刻（取引所 Unix ミリ秒）。
    pub canceled_at: Option<i64>,
    /// 有効期限（取引所 Unix ミリ秒）。
    pub expire_at: Option<i64>,
    /// 発動時刻（取引所 Unix ミリ秒）。
    pub triggered_at: Option<i64>,
}

impl UserOrderUpdate {
    /// 未完了かつ正の残数量を持つ注文であれば [`OpenOrder`] へ変換する。
    ///
    /// 全約定・取消済み、または `remaining_amount` が欠落・非正の場合は `None` を返す。
    pub fn to_open_order(&self) -> Option<OpenOrder> {
        if !self.status.is_open() {
            return None;
        }
        let remaining_amount = self.remaining_amount?;
        if remaining_amount <= Quantity::ZERO {
            return None;
        }
        Some(OpenOrder {
            order_id: self.order_id,
            pair: self.pair.clone(),
            side: self.side,
            order_type: self.order_type,
            remaining_amount,
            price: self.price,
            post_only: self.post_only,
        })
    }
}

impl TryFrom<&BitbankSpotOrderUpdate> for UserOrderUpdate {
    type Error = UserEventConversionError;

    fn try_from(value: &BitbankSpotOrderUpdate) -> Result<Self, Self::Error> {
        let order_id = value
            .order_id
            .as_u64()
            .ok_or(ParseOrderError::InvalidOrderId)?;
        let start_amount = value
            .start_amount
            .as_deref()
            .map(|v| parse_numeric("start_amount", v))
            .transpose()?;
        let remaining_amount = value
            .remaining_amount
            .as_deref()
            .map(|v| parse_numeric("remaining_amount", v))
            .transpose()?;
        let executed_amount = parse_numeric("executed_amount", &value.executed_amount)?;
        let price = value
            .price
            .as_deref()
            .map(|v| parse_numeric("price", v))
            .transpose()?;
        let average_price = parse_numeric("average_price", &value.average_price)?;
        let trigger_price = value
            .trigger_price
            .as_deref()
            .map(|v| parse_numeric("trigger_price", v))
            .transpose()?;
        let ordered_at = parse_timestamp("ordered_at", &value.ordered_at)?;
        let executed_at = value
            .executed_at
            .as_ref()
            .map(|v| parse_timestamp("executed_at", v))
            .transpose()?;
        let canceled_at = value
            .canceled_at
            .as_ref()
            .map(|v| parse_timestamp("canceled_at", v))
            .transpose()?;
        let expire_at = value
            .expire_at
            .as_ref()
            .map(|v| parse_timestamp("expire_at", v))
            .transpose()?;
        let triggered_at = value
            .triggered_at
            .as_ref()
            .map(|v| parse_timestamp("triggered_at", v))
            .transpose()?;

        Ok(Self {
            order_id: OrderId(order_id),
            pair: value.pair.clone(),
            side: value.side.parse()?,
            order_type: value.r#type.parse()?,
            status: value.status.parse()?,
            start_amount,
            remaining_amount,
            executed_amount,
            price,
            average_price,
            trigger_price,
            post_only: value.post_only,
            user_cancelable: value.user_cancelable,
            ordered_at,
            executed_at,
            canceled_at,
            expire_at,
            triggered_at,
        })
    }
}

/// 自分の注文の約定通知。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserTrade {
    /// 約定ID。
    pub trade_id: u64,
    /// 注文ID。
    pub order_id: OrderId,
    /// 通貨ペア。
    pub pair: String,
    /// 売買方向。
    pub side: OrderSide,
    /// 注文種別。
    pub order_type: OrderType,
    /// 約定数量。
    pub amount: Quantity,
    /// 約定価格。
    pub price: Price,
    /// maker / taker 区分。
    pub liquidity: TradeLiquidity,
    /// 基軸通貨の手数料額。
    pub fee_amount_base: Amount,
    /// クオート通貨の手数料額（リベート時は負値）。
    pub fee_amount_quote: Amount,
    /// 約定時刻（取引所 Unix ミリ秒）。
    pub executed_at: i64,
}

impl TryFrom<&BitbankTradeHistoryDatum> for UserTrade {
    type Error = UserEventConversionError;

    fn try_from(value: &BitbankTradeHistoryDatum) -> Result<Self, Self::Error> {
        let trade_id = value
            .trade_id
            .as_u64()
            .ok_or(UserEventConversionError::InvalidTradeId)?;
        let order_id = value
            .order_id
            .as_u64()
            .ok_or(ParseOrderError::InvalidOrderId)?;
        Ok(Self {
            trade_id,
            order_id: OrderId(order_id),
            pair: value.pair.clone(),
            side: value.side.parse()?,
            order_type: value.r#type.parse()?,
            amount: parse_numeric("amount", &value.amount)?,
            price: parse_numeric("price", &value.price)?,
            liquidity: value.maker_taker.parse()?,
            fee_amount_base: parse_numeric("fee_amount_base", &value.fee_amount_base)?,
            fee_amount_quote: parse_numeric("fee_amount_quote", &value.fee_amount_quote)?,
            executed_at: parse_timestamp("executed_at", &value.executed_at)?,
        })
    }
}

impl TryFrom<&BitbankAssetUpdate> for BalanceSnapshot {
    type Error = ParseOrderError;

    fn try_from(value: &BitbankAssetUpdate) -> Result<Self, Self::Error> {
        Ok(Self {
            asset: value.asset.clone(),
            free_amount: parse_numeric("free_amount", &value.free_amount)?,
            locked_amount: parse_numeric("locked_amount", &value.locked_amount)?,
            onhand_amount: parse_numeric("onhand_amount", &value.onhand_amount)?,
        })
    }
}

/// ユーザーイベントストリームの再同期・切断理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserStreamResyncReason {
    /// 通信エラーまたは一時的な HTTP 失敗からの再試行・復旧。
    TransportError,
    /// PubNub トークンの再取得。
    TokenRefreshed,
    /// トークン再取得時に PubNub チャンネルが切り替わり、再接続時のハンドシェイクで受信位置を取り直した。
    ChannelChanged,
    /// ストリームのメッセージまたは応答のデコードに失敗した。
    DecodeFailed,
    /// 受信した通知をドメイン型へ変換できなかった。
    ConversionFailed,
    /// 認証失敗または購読情報の取得失敗。
    AuthFailed,
    /// ストリームが終了または閉じられた。
    StreamClosed,
    /// 収録ログ再生時に切断・欠損区間を観測した。
    CaptureGap,
}

impl UserStreamResyncReason {
    /// 運用ログ向けの固定理由コードを返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TransportError => "transport_error",
            Self::TokenRefreshed => "token_refreshed",
            Self::ChannelChanged => "channel_changed",
            Self::DecodeFailed => "decode_failed",
            Self::ConversionFailed => "conversion_failed",
            Self::AuthFailed => "auth_failed",
            Self::StreamClosed => "stream_closed",
            Self::CaptureGap => "capture_gap",
        }
    }
}

/// ユーザーイベントストリームの接続・再同期状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserStreamStatus {
    /// ストリーム購読が開始された。
    Connected,
    /// 通信断・トークン再取得・チャンネル切替などから復旧した。
    /// 欠落した通知があり得るため、REST API (`account_snapshot`) での照合を推奨する。
    Reconnected { reason: UserStreamResyncReason },
    /// 通知のデコードまたは変換に失敗し、1件以上の通知を破棄した。
    /// ローカル状態を REST API (`account_snapshot`) で照合することを推奨する。
    EventDropped { reason: UserStreamResyncReason },
    /// 一時的に切断し、自動で再試行している。
    Disconnected { reason: UserStreamResyncReason },
    /// 購読タスクが致命的なエラーで停止し、自動復旧しない。
    Terminated { reason: UserStreamResyncReason },
}

impl UserStreamStatus {
    /// 通知の欠落や不整合があり得るため、REST API による状態照合が推奨されるかを返す。
    pub fn requires_resync(&self) -> bool {
        !matches!(self, Self::Connected)
    }
}

/// live trading・paper trading・backtest で戦略が共通して受け取るユーザーイベント。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserEvent {
    /// 新規注文の受付通知（`spot_order_new` 相当）。
    OrderNew(Vec<UserOrderUpdate>),
    /// 注文状態の更新通知（部分約定・全約定・取消など、`spot_order` 相当）。
    OrderUpdated(Vec<UserOrderUpdate>),
    /// 無効になった注文IDの通知（`spot_order_invalidation` 相当）。
    OrderInvalidated(Vec<OrderId>),
    /// 自分の注文の約定通知（`spot_trade` 相当）。
    Trade(Vec<UserTrade>),
    /// 残高の更新通知（`asset_update` 相当）。
    BalanceUpdated(Vec<BalanceSnapshot>),
    /// ユーザーイベントストリームの接続・再同期状態の通知。
    StreamStatus(UserStreamStatus),
}

impl UserEvent {
    /// [`BitbankPrivateEvent`] を共通の [`UserEvent`] へ変換する。
    ///
    /// 販売所注文・入出金・信用取引など、共通の現物注文・約定・残高モデルに含まれない
    /// 通知は `Ok(None)` を返す。必要な場合は [`crate::bitbank_private_stream::BitbankPrivateStream`]
    /// を直接利用する。
    pub fn try_from_bitbank_private(
        event: &BitbankPrivateEvent,
    ) -> Result<Option<Self>, UserEventConversionError> {
        match event {
            BitbankPrivateEvent::AssetUpdate(items) => Ok(Some(Self::BalanceUpdated(
                items
                    .iter()
                    .map(BalanceSnapshot::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            ))),
            BitbankPrivateEvent::SpotOrderNew(items) => Ok(Some(Self::OrderNew(
                items
                    .iter()
                    .map(UserOrderUpdate::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            ))),
            BitbankPrivateEvent::SpotOrder(items) => Ok(Some(Self::OrderUpdated(
                items
                    .iter()
                    .map(UserOrderUpdate::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            ))),
            BitbankPrivateEvent::SpotOrderInvalidation(invalidation) => {
                let ids = invalidation
                    .order_id
                    .iter()
                    .map(|id| {
                        id.as_u64()
                            .map(OrderId)
                            .ok_or(ParseOrderError::InvalidOrderId)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Some(Self::OrderInvalidated(ids)))
            }
            BitbankPrivateEvent::SpotTrade(items) => Ok(Some(Self::Trade(
                items
                    .iter()
                    .map(UserTrade::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            ))),
            BitbankPrivateEvent::DealerOrderNew(_)
            | BitbankPrivateEvent::Withdrawal(_)
            | BitbankPrivateEvent::Deposit(_)
            | BitbankPrivateEvent::MarginPositionUpdate(_)
            | BitbankPrivateEvent::MarginPayableUpdate(_)
            | BitbankPrivateEvent::MarginNoticeUpdate(_) => Ok(None),
        }
    }

    pub(crate) fn event_type(&self) -> &'static str {
        match self {
            Self::OrderNew(_) => "user_order_new",
            Self::OrderUpdated(_) => "user_order_updated",
            Self::OrderInvalidated(_) => "user_order_invalidated",
            Self::Trade(_) => "user_trade",
            Self::BalanceUpdated(_) => "user_balance_updated",
            Self::StreamStatus(_) => "user_stream_status",
        }
    }

    pub(crate) fn pair(&self) -> Option<&str> {
        match self {
            Self::OrderNew(orders) | Self::OrderUpdated(orders) => {
                orders.first().map(|order| order.pair.as_str())
            }
            Self::Trade(trades) => trades.first().map(|trade| trade.pair.as_str()),
            Self::OrderInvalidated(_) | Self::BalanceUpdated(_) | Self::StreamStatus(_) => None,
        }
    }

    pub(crate) fn event_time_ms(&self) -> Option<i64> {
        match self {
            Self::OrderNew(orders) => orders.last().map(|order| order.ordered_at),
            Self::OrderUpdated(orders) => orders.last().map(|order| {
                order
                    .canceled_at
                    .or(order.executed_at)
                    .or(order.triggered_at)
                    .unwrap_or(order.ordered_at)
            }),
            Self::Trade(trades) => trades.last().map(|trade| trade.executed_at),
            Self::OrderInvalidated(_) | Self::BalanceUpdated(_) | Self::StreamStatus(_) => None,
        }
    }
}

/// [`BitbankPrivateEvent`] から [`UserEvent`] への変換エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserEventConversionError {
    /// 注文方向・種別・注文ID・数値フィールドの変換失敗。
    Parse(ParseOrderError),
    /// 未知の注文ステータス。
    UnknownOrderStatus,
    /// 未知の maker/taker 区分。
    UnknownLiquidity,
    /// 表現できない約定ID。
    InvalidTradeId,
    /// 表現できないタイムスタンプ。
    InvalidTimestamp { field: &'static str },
}

impl UserEventConversionError {
    /// 運用ログ向けの固定理由コードを返す。生ペイロードは含めない。
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::Parse(error) => crate::error_diagnostics::parse(error),
            Self::UnknownOrderStatus => "unknown_order_status",
            Self::UnknownLiquidity => "unknown_liquidity",
            Self::InvalidTradeId => "invalid_trade_id",
            Self::InvalidTimestamp { .. } => "invalid_timestamp",
        }
    }

    /// 失敗したフィールド名を返す（特定できる場合）。
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Parse(ParseOrderError::InvalidNumeric { field, .. }) => Some(field.as_str()),
            Self::Parse(ParseOrderError::UnknownSide(_)) => Some("side"),
            Self::Parse(ParseOrderError::UnknownType(_)) => Some("type"),
            Self::Parse(ParseOrderError::InvalidOrderId) => Some("order_id"),
            Self::Parse(ParseOrderError::MissingRemainingAmount) => Some("remaining_amount"),
            Self::UnknownOrderStatus => Some("status"),
            Self::UnknownLiquidity => Some("maker_taker"),
            Self::InvalidTradeId => Some("trade_id"),
            Self::InvalidTimestamp { field } => Some(field),
        }
    }
}

impl fmt::Display for UserEventConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.field() {
            Some(field) => write!(f, "{} at {field}", self.reason_code()),
            None => f.write_str(self.reason_code()),
        }
    }
}

impl std::error::Error for UserEventConversionError {}

impl From<ParseOrderError> for UserEventConversionError {
    fn from(error: ParseOrderError) -> Self {
        Self::Parse(error)
    }
}

fn parse_numeric<T: FromStr<Err = NumericError>>(
    field: &str,
    value: &str,
) -> Result<T, ParseOrderError> {
    value
        .parse()
        .map_err(|error| ParseOrderError::InvalidNumeric {
            field: field.to_owned(),
            error,
        })
}

fn parse_timestamp(field: &'static str, value: &Number) -> Result<i64, UserEventConversionError> {
    value
        .as_i64()
        .ok_or(UserEventConversionError::InvalidTimestamp { field })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book_units::literal;
    use serde_json::json;

    #[test]
    fn converts_bitbank_private_spot_events_into_domain_user_events() {
        let asset_event: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "asset_update",
            "params": [{
                "asset": "jpy",
                "amountPrecision": 0,
                "freeAmount": "900000",
                "lockedAmount": "100000",
                "onhandAmount": "1000000",
                "withdrawingAmount": "0"
            }]
        }))
        .unwrap();
        assert_eq!(
            UserEvent::try_from_bitbank_private(&asset_event).unwrap(),
            Some(UserEvent::BalanceUpdated(vec![BalanceSnapshot {
                asset: "jpy".into(),
                free_amount: literal("900000"),
                locked_amount: literal("100000"),
                onhand_amount: literal("1000000"),
            }]))
        );

        let order_event: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "spot_order_new",
            "params": [{
                "order_id": 42,
                "pair": "btc_jpy",
                "side": "buy",
                "type": "limit",
                "start_amount": "0.1",
                "remaining_amount": "0.1",
                "executed_amount": "0",
                "price": "5000000",
                "average_price": "0",
                "post_only": true,
                "user_cancelable": true,
                "status": "UNFILLED",
                "ordered_at": 1710000000000_i64
            }]
        }))
        .unwrap();
        let Some(UserEvent::OrderNew(orders)) =
            UserEvent::try_from_bitbank_private(&order_event).unwrap()
        else {
            panic!("expected OrderNew");
        };
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].order_id, OrderId(42));
        assert_eq!(orders[0].status, OrderStatus::Unfilled);
        assert!(orders[0].status.is_open());
        assert_eq!(
            orders[0].to_open_order(),
            Some(OpenOrder {
                order_id: OrderId(42),
                pair: "btc_jpy".into(),
                side: OrderSide::Buy,
                order_type: OrderType::Limit,
                remaining_amount: literal("0.1"),
                price: Some(literal("5000000")),
                post_only: Some(true),
            })
        );

        let trade_event: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "spot_trade",
            "params": [{
                "trade_id": 1001,
                "order_id": 42,
                "pair": "btc_jpy",
                "side": "buy",
                "type": "limit",
                "amount": "0.1",
                "price": "5000000",
                "maker_taker": "maker",
                "fee_amount_base": "0",
                "fee_amount_quote": "-100",
                "fee_occurred_amount_quote": "-100",
                "executed_at": 1710000001000_i64
            }]
        }))
        .unwrap();
        assert_eq!(
            UserEvent::try_from_bitbank_private(&trade_event).unwrap(),
            Some(UserEvent::Trade(vec![UserTrade {
                trade_id: 1001,
                order_id: OrderId(42),
                pair: "btc_jpy".into(),
                side: OrderSide::Buy,
                order_type: OrderType::Limit,
                amount: literal("0.1"),
                price: literal("5000000"),
                liquidity: TradeLiquidity::Maker,
                fee_amount_base: literal("0"),
                fee_amount_quote: literal("-100"),
                executed_at: 1710000001000,
            }]))
        );

        let inv_event: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "spot_order_invalidation",
            "params": {"order_id": [1, 2]}
        }))
        .unwrap();
        assert_eq!(
            UserEvent::try_from_bitbank_private(&inv_event).unwrap(),
            Some(UserEvent::OrderInvalidated(vec![OrderId(1), OrderId(2)]))
        );

        let margin_event: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "margin_payable_update",
            "params": [{"amount": "100"}]
        }))
        .unwrap();
        assert_eq!(
            UserEvent::try_from_bitbank_private(&margin_event).unwrap(),
            None
        );
    }

    #[test]
    fn terminal_order_update_does_not_convert_to_open_order() {
        let update: BitbankSpotOrderUpdate = serde_json::from_value(json!({
            "order_id": 7,
            "pair": "btc_jpy",
            "side": "sell",
            "type": "limit",
            "start_amount": "0.5",
            "remaining_amount": "0.2",
            "executed_amount": "0.3",
            "price": "5000000",
            "average_price": "5000000",
            "user_cancelable": false,
            "status": "CANCELED_PARTIALLY_FILLED",
            "ordered_at": 100,
            "canceled_at": 200
        }))
        .unwrap();
        let converted = UserOrderUpdate::try_from(&update).unwrap();
        assert!(converted.status.is_terminal());
        assert_eq!(converted.to_open_order(), None);
    }

    #[test]
    fn rejects_invalid_fields_with_safe_reason_code() {
        let bad_status: BitbankPrivateEvent = serde_json::from_value(json!({
            "method": "spot_order",
            "params": [{
                "order_id": 7,
                "pair": "btc_jpy",
                "side": "sell",
                "type": "limit",
                "remaining_amount": "0.2",
                "executed_amount": "0",
                "price": "5000000",
                "average_price": "0",
                "user_cancelable": false,
                "status": "SECRET_UNKNOWN",
                "ordered_at": 100
            }]
        }))
        .unwrap();
        let err = UserEvent::try_from_bitbank_private(&bad_status).unwrap_err();
        assert_eq!(err.reason_code(), "unknown_order_status");
        assert_eq!(err.field(), Some("status"));
        assert!(!err.to_string().contains("SECRET_UNKNOWN"));
    }
}
