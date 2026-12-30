use std::{future::Future, pin::Pin};

use crate::{
    bitbank_private::{BitbankPrivateApiClient, CancelOrdersError, InvalidCancelOrderCount},
    bitbank_structs::{
        BitbankActiveOrdersResponse, BitbankAssetsData, BitbankChannelAndTokenResponse,
    },
    market_event::MarketEvent,
    order_domain::{
        BalanceSnapshot, DesiredLimitOrder, OpenOrder, OrderId, OrderType, ParseOrderError,
    },
    paper_execution::PaperExecutionError,
};

/// 取引操作の結果を返す、スレッド間で送信可能なFuture。
pub type TradingVenueFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, TradingVenueError>> + Send + 'a>>;

#[derive(Debug)]
pub enum TradingVenueError {
    Numeric(crate::book_units::NumericError),
    Bitbank(Option<crypto_botters::bitbank::BitbankHandleError>),
    Parse(ParseOrderError),
    Paper(PaperExecutionError),
    InvalidCancelOrderCount(InvalidCancelOrderCount),
    StatePoisoned,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AccountSnapshot {
    pub open_orders: Vec<OpenOrder>,
    pub balances: Vec<BalanceSnapshot>,
    /// 模擬照会の採取・受信時刻と、採取時点で判明していた確定範囲。
    /// 実APIではサーバー内の採取時刻を観測できないためNone。
    pub query: Option<AccountQueryMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountObservation {
    pub request_id: u64,
    pub requested_local_ms: i64,
    pub sampled_local_ms: i64,
    pub sampled_exchange_ms: i64,
    pub received_local_ms: Option<i64>,
    pub watermark_ms: Option<i64>,
    pub unsettled: bool,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountQueryMetadata {
    pub orders: AccountObservation,
    pub balances: AccountObservation,
    pub completed_local_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlacementRequest {
    pub order: DesiredLimitOrder,
}

impl From<DesiredLimitOrder> for PlacementRequest {
    fn from(order: DesiredLimitOrder) -> Self {
        Self { order }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlacedOrder {
    pub order_id: Option<OrderId>,
}

/// 一括取消で確認できた注文別の結果。応答にない注文 ID は未確認。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CancelOrdersResult {
    pub orders: Vec<CancelOrderResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CancelOrderResult {
    pub order_id: OrderId,
    pub status: CancelOrderStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CancelOrderStatus {
    /// bitbank が返したステータス文字列。
    Reported(String),
    /// paper venue が受け付けた取消。watermark での確定待ち。
    Pending,
}

/// 注文操作と口座取得の共通インターフェース。
/// Cloneした値も同じ口座・注文状態を共有すること。
pub trait TradingVenue: Clone + Send + Sync + 'static {
    /// Non-sensitive execution mode for operational logs.
    fn mode(&self) -> &'static str {
        "custom"
    }
    /// 戦略へ渡す操作窓口。実行基盤の権限を引き継がない。
    fn strategy_view(&self) -> Self {
        self.clone()
    }

    fn simulation_config(&self) -> Option<crate::simulation::SimulationConfig> {
        None
    }
    fn simulation_time_model(&self) -> crate::paper_execution::PaperTimeModel {
        Default::default()
    }
    fn begin_simulation(&self) -> Result<(), TradingVenueError> {
        Ok(())
    }

    /// 模擬venue内部イベントの次のローカル期限。
    fn next_internal_time(&self) -> Option<i64> {
        None
    }
    /// 指定したローカル時刻までの内部イベントを実行する。
    fn process_internal_events(&self, _local_ms: i64) -> Result<(), TradingVenueError> {
        Ok(())
    }
    /// 再生時計。実時計のvenueではNone。
    fn current_time_ms(&self) -> Option<i64> {
        None
    }
    /// 子タスクから内部予約が追加された際に再生ドライバーを起床する。
    fn set_replay_waker(&self, _waker: Option<std::task::Waker>) {}
    /// 起床通知の登録と、仮想期限をランナーが管理する期間を区別する。
    fn set_replay_driver(&self, _active: bool) {}
    /// オフライン入力の処理前に再生時計を更新する。
    fn advance_replay_time(&self, _time_ms: i64) -> Result<(), TradingVenueError> {
        Ok(())
    }

    /// 未応答の操作または未通知の状態更新があるか。詳細診断を構築せず判定する。
    /// 内部イベントを扱うvenueは、その保留状態に合わせて実装する。
    fn has_pending_operations(&self) -> bool {
        false
    }

    /// paper/backtestの確定状態。終了時にも保存し、未確定評価を識別する。
    fn paper_settlement_status(&self) -> Option<crate::paper_execution::PaperSettlementStatus> {
        None
    }

    /// 終了時の監査状態を保存する。通常の口座情報と保留操作を含み、全キューの複製は不要。
    fn record_paper_settlement(&self) {}

    /// 切断・入力欠損をvenueに伝える。再接続後も評価の異常は残す。
    fn mark_market_incomplete(&self, _reason: &str) {}

    /// ユーザーイベント（Private Stream 相当の push 通知）の配信が有効か。
    fn user_events_enabled(&self) -> bool {
        false
    }

    /// ユーザーイベント（Private Stream 相当の push 通知）の配信を有効化する。
    /// `BitbankBotBuilder::with_user_events` から呼ばれる。
    fn enable_user_events(&self) {}

    /// 模擬venueで通知時刻に達したユーザーイベントを取り出す。
    /// 戦略用の `strategy_view()` では空を返し、実行基盤だけが配送する。
    fn drain_user_events(&self) -> Vec<(i64, crate::user_event::UserEvent)> {
        Vec::new()
    }

    #[doc(hidden)]
    fn bitbank_private_stream_source(
        &self,
    ) -> Option<crate::bitbank_private_stream::PrivateStreamSource> {
        None
    }

    /// Private Stream の接続・トークン更新に使う認証情報を取得する。
    ///
    /// レート制限や共有 QUERY 予算を管理するラッパーは、このメソッドで予算を確保してから
    /// 内側の venue へ委譲する。[`Self::bitbank_private_stream_source`] が返す
    /// [`crate::bitbank_private_stream::PrivateStreamSource`] に
    /// [`crate::bitbank_private_stream::PrivateStreamSource::with_trading_venue`] を適用すると、
    /// Private Stream は認証情報をこのメソッド経由で取得する。
    /// 対応しない venue は [`TradingVenueError::Unavailable`] を返す。
    fn private_stream_credentials(&self) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }

    fn recorder(&self) -> Option<crate::execution_recording::ExecutionRecorder> {
        None
    }
    /// ペアを指定せず口座全体の残高を照会する。
    ///
    /// live trading では `GET /user/assets` だけを使い、paper trading と backtest では
    /// 残高照会用の遅延に従う。残高照会に対応しない venue は `Unavailable` を返す。
    fn balances(&self) -> TradingVenueFuture<'_, Vec<BalanceSnapshot>> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }

    /// 指定ペアのアクティブ注文だけを照会する。
    ///
    /// live trading では `GET /user/spot/active_orders` の 1 GET だけを使い、
    /// 残高照会（`GET /user/assets`）は発行しない。paper trading と backtest では
    /// 注文一覧照会用の遅延に従う。残高が不要な注文確認や取消後のリカバリ照会に使う。
    /// 対応しない venue は [`TradingVenueError::Unavailable`] を返す。
    fn open_orders<'a>(&'a self, _pair: &'a str) -> TradingVenueFuture<'a, Vec<OpenOrder>> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }

    fn account_snapshot<'a>(&'a self, pair: &'a str) -> TradingVenueFuture<'a, AccountSnapshot>;

    /// キャッシュ同期用にスナップショットを取得する。
    ///
    /// レート制限などの送信前待機がある実装では、枠を確保してから最初の REST 照会を
    /// 開始する直前に `begin_sync` を一度呼ぶ。既定実装は [`Self::account_snapshot`] の
    /// 呼び出し前に通知のバッファリングを開始する。
    fn account_snapshot_for_sync<'a>(
        &'a self,
        pair: &'a str,
        begin_sync: impl FnOnce() + Send + 'a,
    ) -> TradingVenueFuture<'a, AccountSnapshot> {
        Box::pin(async move {
            begin_sync();
            self.account_snapshot(pair).await
        })
    }

    fn place_order(&self, request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder>;

    /// 1〜30件の取消を要求し、確認できた注文別のステータスを返す。
    /// 件数が範囲外なら `InvalidCancelOrderCount` を返す。分割は呼び出し側で行う。
    /// 結果に含まれない注文 ID の取消状態は未確認。
    fn cancel_orders<'a>(
        &'a self,
        pair: &'a str,
        order_ids: Vec<OrderId>,
    ) -> TradingVenueFuture<'a, CancelOrdersResult>;

    /// 内部市場への適用。元のローカル受信時刻は診断用に保持する。
    fn on_simulation_market(
        &self,
        event: &MarketEvent,
        _received_at_ms: i64,
    ) -> Result<(), TradingVenueError> {
        self.on_market_event_recovering(event)
    }

    /// ボットが戦略へ市場データを渡す前に呼ぶ処理。
    /// paper tradingでは公開約定を登録し、設定したwatermarkまで注文と残高を確定する。
    /// live tradingでは約定・残高を取引所が管理するため、ここでは何もしない。
    fn on_market_event(&self, _event: &MarketEvent) -> Result<(), TradingVenueError> {
        Ok(())
    }

    /// 欠損を記録しながら市場入力を継続するときの処理。
    /// paper tradingでは執行の未確定状態だけを理由に配送を止めない。
    /// 発注・確定の制限は解除せず、状態ロックなどの実行エラーは引き続き返す。
    fn on_market_event_recovering(&self, event: &MarketEvent) -> Result<(), TradingVenueError> {
        self.on_market_event(event)
    }
}

/// 市場データ閲覧専用。注文・口座操作は利用できない。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTradingVenue;

impl TradingVenue for NoTradingVenue {
    fn mode(&self) -> &'static str {
        "market_data"
    }
    fn account_snapshot<'a>(&'a self, _pair: &'a str) -> TradingVenueFuture<'a, AccountSnapshot> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }

    fn place_order(&self, _request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }

    fn cancel_orders<'a>(
        &'a self,
        _pair: &'a str,
        _order_ids: Vec<OrderId>,
    ) -> TradingVenueFuture<'a, CancelOrdersResult> {
        Box::pin(async { Err(TradingVenueError::Unavailable) })
    }
}

fn convert_account_snapshot(
    orders: BitbankActiveOrdersResponse,
    assets: BitbankAssetsData,
) -> Result<AccountSnapshot, TradingVenueError> {
    Ok(AccountSnapshot {
        open_orders: convert_open_orders(orders)?,
        balances: convert_balances(assets)?,
        query: None,
    })
}

fn convert_open_orders(
    orders: BitbankActiveOrdersResponse,
) -> Result<Vec<OpenOrder>, TradingVenueError> {
    orders
        .orders
        .iter()
        .map(OpenOrder::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(TradingVenueError::Parse)
}

fn convert_balances(assets: BitbankAssetsData) -> Result<Vec<BalanceSnapshot>, TradingVenueError> {
    assets
        .assets
        .iter()
        .map(BalanceSnapshot::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(TradingVenueError::Parse)
}

#[derive(Clone)]
pub struct BitbankTradingVenue {
    recorder: Option<crate::execution_recording::ExecutionRecorder>,
    api_client: BitbankPrivateApiClient,
    private_stream_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    private_stream_endpoint: Option<reqwest::Url>,
    execution_access: bool,
}

impl BitbankTradingVenue {
    pub fn with_recorder(
        mut self,
        recorder: crate::execution_recording::ExecutionRecorder,
    ) -> Self {
        self.api_client = self.api_client.with_recorder(recorder.clone());
        self.recorder = Some(recorder);
        self
    }

    pub fn new(api_client: BitbankPrivateApiClient) -> Self {
        Self {
            api_client,
            recorder: None,
            private_stream_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            private_stream_endpoint: None,
            execution_access: true,
        }
    }

    /// `BitbankBotBuilder` での起動時に bitbank Private Stream を購読し、
    /// `BotEvent::User` として戦略へ配送する設定を有効にする。
    pub fn with_private_stream(self) -> Self {
        self.private_stream_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_private_stream_endpoint(mut self, endpoint: reqwest::Url) -> Self {
        self.private_stream_endpoint = Some(endpoint);
        self.with_private_stream()
    }
}

impl TradingVenue for BitbankTradingVenue {
    fn mode(&self) -> &'static str {
        "live"
    }
    fn strategy_view(&self) -> Self {
        let mut view = self.clone();
        view.execution_access = false;
        view
    }
    fn user_events_enabled(&self) -> bool {
        self.execution_access
            && self
                .private_stream_enabled
                .load(std::sync::atomic::Ordering::SeqCst)
    }
    fn enable_user_events(&self) {
        if self.execution_access {
            self.private_stream_enabled
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn bitbank_private_stream_source(
        &self,
    ) -> Option<crate::bitbank_private_stream::PrivateStreamSource> {
        self.execution_access.then(|| {
            crate::bitbank_private_stream::PrivateStreamSource::from_client(
                self.api_client.clone(),
                self.private_stream_endpoint.clone(),
            )
        })
    }
    fn private_stream_credentials(&self) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse> {
        Box::pin(async move {
            if !self.execution_access {
                return Err(TradingVenueError::Unavailable);
            }
            self.api_client
                .get_channel_and_token()
                .await
                .map_err(TradingVenueError::Bitbank)
        })
    }
    fn recorder(&self) -> Option<crate::execution_recording::ExecutionRecorder> {
        self.recorder.clone()
    }

    fn balances(&self) -> TradingVenueFuture<'_, Vec<BalanceSnapshot>> {
        Box::pin(crate::execution_recording::operation(
            self.recorder.as_ref(),
            "balances",
            serde_json::json!({}),
            async move {
                let assets = self
                    .api_client
                    .get_assets()
                    .await
                    .map_err(TradingVenueError::Bitbank)?;
                convert_balances(assets)
            },
        ))
    }

    fn open_orders<'a>(&'a self, pair: &'a str) -> TradingVenueFuture<'a, Vec<OpenOrder>> {
        Box::pin(crate::execution_recording::operation(
            self.recorder.as_ref(),
            "open_orders",
            serde_json::json!({"pair":pair}),
            async move {
                let orders = self
                    .api_client
                    .get_active_orders(Some(pair), None, None, None, None, None)
                    .await
                    .map_err(TradingVenueError::Bitbank)?;
                convert_open_orders(orders)
            },
        ))
    }

    fn account_snapshot<'a>(&'a self, pair: &'a str) -> TradingVenueFuture<'a, AccountSnapshot> {
        Box::pin(crate::execution_recording::operation(
            self.recorder.as_ref(),
            "account_snapshot",
            serde_json::json!({"pair":pair}),
            async move {
                let (orders, assets) = tokio::join!(
                    self.api_client
                        .get_active_orders(Some(pair), None, None, None, None, None),
                    self.api_client.get_assets()
                );
                let orders = orders.map_err(TradingVenueError::Bitbank)?;
                let assets = assets.map_err(TradingVenueError::Bitbank)?;
                convert_account_snapshot(orders, assets)
            },
        ))
    }

    fn place_order(&self, request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder> {
        Box::pin(crate::execution_recording::operation(
            self.recorder.as_ref(),
            "place_order",
            serde_json::json!(&request),
            async move {
                let order = request.order;
                if order.amount <= crate::book_units::Quantity::ZERO
                    || order.price <= crate::book_units::Price::ZERO
                {
                    return Err(TradingVenueError::Numeric(
                        crate::book_units::NumericError::Invalid,
                    ));
                }
                order
                    .price
                    .notional(order.amount)
                    .map_err(TradingVenueError::Numeric)?;
                let response = self
                    .api_client
                    .post_order(
                        &order.pair,
                        &order.amount.to_string(),
                        Some(&order.price.to_string()),
                        order.side.as_str(),
                        OrderType::Limit.as_str(),
                        order.post_only,
                        None,
                    )
                    .await
                    .map_err(TradingVenueError::Bitbank)?;

                Ok(PlacedOrder {
                    order_id: response.order_id.as_u64().map(OrderId),
                })
            },
        ))
    }

    fn cancel_orders<'a>(
        &'a self,
        pair: &'a str,
        order_ids: Vec<OrderId>,
    ) -> TradingVenueFuture<'a, CancelOrdersResult> {
        Box::pin(crate::execution_recording::operation(
            self.recorder.as_ref(),
            "cancel_orders",
            serde_json::json!({"pair":pair,"order_ids":order_ids}),
            async move {
                let response = self
                    .api_client
                    .post_cancel_orders(
                        pair,
                        order_ids.into_iter().map(|order_id| order_id.0).collect(),
                    )
                    .await
                    .map_err(|error| match error {
                        CancelOrdersError::InvalidCount(count) => {
                            TradingVenueError::InvalidCancelOrderCount(count)
                        }
                        CancelOrdersError::Bitbank(error) => TradingVenueError::Bitbank(error),
                    })?;
                let orders = response
                    .orders
                    .into_iter()
                    .map(|order| {
                        let id = order
                            .order_id
                            .as_u64()
                            .ok_or(TradingVenueError::Parse(ParseOrderError::InvalidOrderId))?;
                        Ok(CancelOrderResult {
                            order_id: OrderId(id),
                            status: CancelOrderStatus::Reported(order.status),
                        })
                    })
                    .collect::<Result<_, _>>()?;
                Ok(CancelOrdersResult { orders })
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book_units::literal;
    use crate::order_domain::OrderSide;
    use serde_json::json;

    #[tokio::test]
    async fn market_data_venue_has_no_order_or_account_operations() {
        let event = MarketEvent::Transactions {
            pair: "btc_jpy".into(),
            transactions: vec![],
        };
        NoTradingVenue.on_market_event(&event).unwrap();
        assert!(matches!(
            NoTradingVenue.account_snapshot("btc_jpy").await,
            Err(TradingVenueError::Unavailable)
        ));
        assert!(matches!(
            NoTradingVenue.open_orders("btc_jpy").await,
            Err(TradingVenueError::Unavailable)
        ));
        let request =
            DesiredLimitOrder::limit("btc_jpy".into(), OrderSide::Buy, literal("1"), literal("1"))
                .into();
        assert!(matches!(
            NoTradingVenue.place_order(request).await,
            Err(TradingVenueError::Unavailable)
        ));
        assert!(matches!(
            NoTradingVenue.cancel_orders("btc_jpy", vec![]).await,
            Err(TradingVenueError::Unavailable)
        ));
        let live = BitbankTradingVenue::new(BitbankPrivateApiClient::new(
            "unused".into(),
            "unused".into(),
            None,
        ));
        live.on_market_event(&event).unwrap();
    }

    #[test]
    fn live_snapshot_converts_orders_and_balances_together() {
        let orders: BitbankActiveOrdersResponse = serde_json::from_value(json!({
            "orders": [{
                "order_id": 7,
                "pair": "btc_jpy",
                "side": "buy",
                "position_side": null,
                "type": "limit",
                "start_amount": "0.2",
                "remaining_amount": "0.1",
                "executed_amount": "0.1",
                "price": "5000000",
                "post_only": true,
                "user_cancelable": true,
                "average_price": "0",
                "ordered_at": 1710000000000_u64,
                "expire_at": null,
                "trigger_price": null,
                "status": "PARTIALLY_FILLED"
            }]
        }))
        .unwrap();
        let assets: BitbankAssetsData = serde_json::from_value(json!({
            "assets": [{
                "asset": "jpy",
                "free_amount": "500000",
                "amount_precision": 0,
                "onhand_amount": "1000000",
                "locked_amount": "500000",
                "withdrawing_amount": "0",
                "withdrawal_fee": "0",
                "stop_deposit": false,
                "stop_withdrawal": false,
                "network_list": null,
                "collateral_ratio": "0"
            }]
        }))
        .unwrap();
        let snapshot = convert_account_snapshot(orders, assets).unwrap();
        assert_eq!(snapshot.open_orders[0].side, OrderSide::Buy);
        assert_eq!(snapshot.open_orders[0].remaining_amount, literal("0.1"));
        assert_eq!(snapshot.balances[0].locked_amount, literal("500000"));
    }
}
