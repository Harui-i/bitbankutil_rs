use crate::bitbank_structs::{
    BitbankCircuitBreakInfo, BitbankDepth, BitbankTickerResponse, BitbankTransactionDatum,
    DepthDelta, SharedDepthLevels,
};
use crate::book_units::{Price, Quantity};
use crate::depth::Depth;
use crate::order_domain::{OrderSide, ParseOrderError};
use serde_json::Number;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MarketTicker {
    pub sell: Option<String>,
    pub buy: Option<String>,
    pub high: String,
    pub low: String,
    pub open: String,
    pub last: String,
    pub vol: String,
    pub timestamp: Number,
}

impl From<BitbankTickerResponse> for MarketTicker {
    fn from(ticker: BitbankTickerResponse) -> Self {
        Self {
            sell: ticker.sell,
            buy: ticker.buy,
            high: ticker.high,
            low: ticker.low,
            open: ticker.open,
            last: ticker.last,
            vol: ticker.vol,
            timestamp: ticker.timestamp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MarketTrade {
    pub amount: Quantity,
    pub executed_at: i64,
    pub price: Price,
    pub side: OrderSide,
    pub transaction_id: i64,
}

impl TryFrom<BitbankTransactionDatum> for MarketTrade {
    type Error = MarketEventConversionError;

    fn try_from(trade: BitbankTransactionDatum) -> Result<Self, Self::Error> {
        Ok(Self {
            amount: trade.amount,
            executed_at: trade.executed_at,
            price: trade.price,
            side: trade.side.parse()?,
            transaction_id: trade.transaction_id,
        })
    }
}

#[derive(Debug, Clone)]
pub struct MarketDepthSnapshot {
    asks: SharedDepthLevels,
    bids: SharedDepthLevels,
    revision: Arc<()>,
    changes: Option<DepthDelta>,
    last_timestamp: i64,
    is_complete: bool,
    is_diff: bool,
}

impl MarketDepthSnapshot {
    /// 全板をBTreeMapへ実体化せず、指定sideを価格昇順に走査する。
    pub fn levels(&self, side: OrderSide) -> impl DoubleEndedIterator<Item = (&Price, &Quantity)> {
        match side {
            OrderSide::Buy => &self.bids,
            OrderSide::Sell => &self.asks,
        }
        .iter()
    }
    pub fn lowest_price(&self, side: OrderSide) -> Option<Price> {
        match side {
            OrderSide::Buy => &self.bids,
            OrderSide::Sell => &self.asks,
        }
        .first_key_value()
        .map(|(p, _)| *p)
    }
    pub fn highest_price(&self, side: OrderSide) -> Option<Price> {
        match side {
            OrderSide::Buy => &self.bids,
            OrderSide::Sell => &self.asks,
        }
        .last_key_value()
        .map(|(p, _)| *p)
    }
    pub fn quantity_at(&self, side: OrderSide, price: &Price) -> Option<Quantity> {
        match side {
            OrderSide::Buy => &self.bids,
            OrderSide::Sell => &self.asks,
        }
        .get(price)
        .copied()
    }
    pub fn new(
        asks: crate::book_units::Levels,
        bids: crate::book_units::Levels,
        last_timestamp: i64,
    ) -> Self {
        Self {
            asks: Arc::new(asks.into()),
            bids: Arc::new(bids.into()),
            revision: Arc::new(()),
            changes: None,
            last_timestamp,
            is_complete: true,
            is_diff: false,
        }
    }

    pub fn empty() -> Self {
        Self {
            asks: Arc::new(crate::depth_levels::DepthLevels::default()),
            bids: Arc::new(crate::depth_levels::DepthLevels::default()),
            revision: Arc::new(()),
            changes: None,
            last_timestamp: 0,
            is_complete: false,
            is_diff: false,
        }
    }

    /// 直前の板から継続した更新なら変更価格だけを返す。
    /// 要素は(side, 10^-8単位の価格, 10^-8単位の数量)。数量0は削除。
    /// 接続切替・更新の取りこぼしではNoneを返すため全体を再同期する。
    /// 同じ接続の全体板についても、直前の復元板との差分を返す。
    pub fn changes_since(&self, previous: &Self) -> Option<&[(OrderSide, Price, Quantity)]> {
        if Arc::ptr_eq(&self.revision, &previous.revision) {
            return Some(&[]);
        }
        self.changes.as_ref().and_then(|delta| {
            Arc::ptr_eq(&delta.previous, &previous.revision).then_some(delta.levels.as_ref())
        })
    }

    pub fn last_timestamp(&self) -> i64 {
        self.last_timestamp
    }

    pub fn is_complete(&self) -> bool {
        self.is_complete
    }

    /// 差分更新（depth_diff）から作った板ならtrue。
    pub fn is_diff(&self) -> bool {
        self.is_diff
    }

    pub(crate) fn set_is_diff(&mut self, is_diff: bool) {
        self.is_diff = is_diff;
    }
}

impl PartialEq for MarketDepthSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.asks == other.asks
            && self.bids == other.bids
            && self.last_timestamp == other.last_timestamp
            && self.is_complete == other.is_complete
    }
}

// Each disk block starts with a full snapshot. Later snapshots use the already
// compiled price changes, preserving structural sharing and changes_since().
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum StoredDepth {
    Full {
        asks: crate::book_units::Levels,
        bids: crate::book_units::Levels,
        timestamp: i64,
        complete: bool,
        #[serde(default)]
        is_diff: bool,
    },
    Delta {
        levels: Vec<(OrderSide, Price, Quantity)>,
        timestamp: i64,
        complete: bool,
        #[serde(default)]
        is_diff: bool,
    },
}
impl MarketDepthSnapshot {
    pub(crate) fn store(&self, previous: Option<&Self>) -> StoredDepth {
        if let Some(levels) = previous.and_then(|p| self.changes_since(p)) {
            StoredDepth::Delta {
                levels: levels.to_vec(),
                timestamp: self.last_timestamp,
                complete: self.is_complete,
                is_diff: self.is_diff,
            }
        } else {
            StoredDepth::Full {
                asks: self.asks.iter().map(|(&p, &q)| (p, q)).collect(),
                bids: self.bids.iter().map(|(&p, &q)| (p, q)).collect(),
                timestamp: self.last_timestamp,
                complete: self.is_complete,
                is_diff: self.is_diff,
            }
        }
    }
    pub(crate) fn restore(stored: StoredDepth, previous: Option<&Self>) -> Result<Self, String> {
        match stored {
            StoredDepth::Full {
                asks,
                bids,
                timestamp,
                complete,
                is_diff,
            } => {
                let mut result = Self::new(asks, bids, timestamp);
                result.is_complete = complete;
                result.is_diff = is_diff;
                Ok(result)
            }
            StoredDepth::Delta {
                levels,
                timestamp,
                complete,
                is_diff,
            } => {
                let previous = previous.ok_or("compiled depth delta without predecessor")?;
                let mut result = previous.clone();
                for &(side, price, quantity) in &levels {
                    let book = Arc::make_mut(match side {
                        OrderSide::Buy => &mut result.bids,
                        OrderSide::Sell => &mut result.asks,
                    });
                    if quantity == Quantity::ZERO {
                        book.remove(&price);
                    } else {
                        book.insert(price, quantity);
                    }
                }
                result.revision = Arc::new(());
                result.changes = Some(DepthDelta {
                    previous: previous.revision.clone(),
                    levels: levels.into(),
                });
                result.last_timestamp = timestamp;
                result.is_complete = complete;
                result.is_diff = is_diff;
                Ok(result)
            }
        }
    }
}

impl Depth for MarketDepthSnapshot {
    fn asks(&self) -> &BTreeMap<Price, Quantity> {
        self.asks.materialize()
    }
    fn bids(&self) -> &BTreeMap<Price, Quantity> {
        self.bids.materialize()
    }
    fn best_ask(&self) -> Option<(&Price, &Quantity)> {
        self.asks.first_key_value()
    }
    fn best_bid(&self) -> Option<(&Price, &Quantity)> {
        self.bids.last_key_value()
    }
}

impl fmt::Display for MarketDepthSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f)?;
        self.format_depth(Some(20), f)
    }
}

impl From<&BitbankDepth> for MarketDepthSnapshot {
    fn from(depth: &BitbankDepth) -> Self {
        Self {
            asks: depth.asks.clone(),
            bids: depth.bids.clone(),
            revision: depth.revision.clone(),
            changes: depth.changes.clone(),
            last_timestamp: depth.last_timestamp(),
            is_complete: depth.is_complete(),
            is_diff: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MarketCircuitBreakInfo {
    pub mode: String,
    pub estimated_itayose_price: Option<String>,
    pub estimated_itayose_amount: Option<String>,
    pub itayose_upper_price: Option<String>,
    pub itayose_lower_price: Option<String>,
    pub upper_trigger_price: Option<String>,
    pub lower_trigger_price: Option<String>,
    pub fee_type: String,
    pub reopen_timestamp: Option<Number>,
    pub timestamp: Number,
}

impl From<BitbankCircuitBreakInfo> for MarketCircuitBreakInfo {
    fn from(info: BitbankCircuitBreakInfo) -> Self {
        Self {
            mode: info.mode,
            estimated_itayose_price: info.estimated_itayose_price,
            estimated_itayose_amount: info.estimated_itayose_amount,
            itayose_upper_price: info.itayose_upper_price,
            itayose_lower_price: info.itayose_lower_price,
            upper_trigger_price: info.upper_trigger_price,
            lower_trigger_price: info.lower_trigger_price,
            fee_type: info.fee_type,
            reopen_timestamp: info.reopen_timestamp,
            timestamp: info.timestamp,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MarketEvent {
    Ticker {
        pair: String,
        ticker: MarketTicker,
    },
    Transactions {
        pair: String,
        transactions: Vec<MarketTrade>,
    },
    DepthUpdated {
        pair: String,
        depth: MarketDepthSnapshot,
    },
    CircuitBreakInfo {
        pair: String,
        info: MarketCircuitBreakInfo,
    },
    /// 取引モード通知が欠落した。次の通知で取引モードを確定する。
    MarketModeUnavailable {
        pair: String,
    },
    /// 公開約定通知が欠落した。取引履歴は完全板から復元できない。
    TradeStreamIncomplete {
        pair: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketEventConversionError {
    InvalidDepth(crate::bitbank_structs::DepthValidationError),
    InvalidTradeSide(ParseOrderError),
}

impl From<ParseOrderError> for MarketEventConversionError {
    fn from(err: ParseOrderError) -> Self {
        Self::InvalidTradeSide(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_can_walk_from_either_end_across_chunks() {
        let depth = MarketDepthSnapshot::new(
            (21..=40).map(|price| (price.into(), 1.into())).collect(),
            (1..=20).map(|price| (price.into(), 1.into())).collect(),
            0,
        );
        let bids: Vec<_> = depth
            .levels(OrderSide::Buy)
            .rev()
            .take(10)
            .map(|(&price, _)| price)
            .collect();
        assert_eq!(bids, (11..=20).rev().map(Price::from).collect::<Vec<_>>());
        let asks: Vec<_> = depth
            .levels(OrderSide::Sell)
            .take(10)
            .map(|(&price, _)| price)
            .collect();
        assert_eq!(asks, (21..=30).map(Price::from).collect::<Vec<_>>());
    }

    #[test]
    fn diff_flag_survives_storage_and_restore_with_legacy_default() {
        let mut depth = MarketDepthSnapshot::new(
            [(110.into(), 1.into())].into(),
            [(90.into(), 1.into())].into(),
            100,
        );
        assert!(!depth.is_diff());
        depth.set_is_diff(true);
        let stored = depth.store(None);
        let json = serde_json::to_value(&stored).unwrap();
        let restored: StoredDepth =
            serde_json::from_value(json.clone()).expect("roundtrip stored depth");
        let restored = MarketDepthSnapshot::restore(restored, None).unwrap();
        assert!(restored.is_diff());
        assert_eq!(restored, depth);

        let mut legacy = json;
        legacy
            .as_object_mut()
            .unwrap()
            .values_mut()
            .for_each(|value| {
                value.as_object_mut().unwrap().remove("is_diff");
            });
        let legacy: StoredDepth = serde_json::from_value(legacy).unwrap();
        let legacy = MarketDepthSnapshot::restore(legacy, None).unwrap();
        assert!(!legacy.is_diff());
    }
}
