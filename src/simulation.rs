//! 発生時刻で内部市場を再生し、受信時刻で戦略へ配送する共通ドライバ。
use crate::{
    bitbank_bot::{
        BitbankInboundMessage, BitbankMarketEventConverter, BotEvent, BotRunner, BotStrategy,
        InputId,
    },
    market_event::{MarketDepthSnapshot, MarketEvent, MarketTrade},
    paper_execution::{PaperExecutionError, PaperTimeModel},
    trading_venue::TradingVenue,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, VecDeque},
    sync::Arc,
};

/// 同一の市場・操作・配送順序をasync戦略と同期戦略で共有する内部境界。
pub(crate) trait ReplayRuntime {
    type CustomEvent: Send + 'static;
    fn simulation_config(&self) -> Option<SimulationConfig>;
    fn simulation_time_model(&self) -> PaperTimeModel;
    fn begin_simulation(&mut self) -> Result<(), String>;
    fn mark_market_incomplete(&mut self, reason: &str);
    fn recorder(&self) -> Option<crate::execution_recording::ExecutionRecorder>;
    fn paper_settlement_status(&self) -> Option<crate::paper_execution::PaperSettlementStatus>;
    fn record_paper_settlement(&self);
    fn on_simulation_market(
        &mut self,
        event: &MarketEvent,
        received_at_ms: i64,
    ) -> Result<(), String>;
    fn process_internal_events(&mut self, time: i64) -> Result<(), String>;
    fn advance_time(&mut self, time: i64) -> Result<(), String>;
    fn next_internal_time(&self) -> Option<i64>;
    fn now_ms(&self) -> Option<i64>;
    fn pending_scheduled(&self) -> Vec<crate::bitbank_bot::ScheduledEventInfo>;
    fn handler_pending(&self) -> bool;
    fn pending_delivery_count(&self) -> usize;
    fn stop_pending_handler(&mut self);
    fn enqueue_simulation_delivery(
        &mut self,
        time: i64,
        id: Option<InputId>,
        market_id: Option<u64>,
        event: BotEvent<Self::CustomEvent>,
        recovery: bool,
    ) -> Result<(), String>;
    fn tick(&mut self, time: i64) -> impl std::future::Future<Output = Result<(), String>>;
}
impl<S: BotStrategy<V>, V: TradingVenue> ReplayRuntime for BotRunner<S, V> {
    type CustomEvent = S::CustomEvent;
    fn simulation_config(&self) -> Option<SimulationConfig> {
        self.venue().simulation_config()
    }
    fn simulation_time_model(&self) -> PaperTimeModel {
        self.venue().simulation_time_model()
    }
    fn begin_simulation(&mut self) -> Result<(), String> {
        self.venue()
            .begin_simulation()
            .map_err(|e| format!("{e:?}"))
    }
    fn mark_market_incomplete(&mut self, reason: &str) {
        self.venue().mark_market_incomplete(reason)
    }
    fn recorder(&self) -> Option<crate::execution_recording::ExecutionRecorder> {
        self.venue().recorder()
    }
    fn paper_settlement_status(&self) -> Option<crate::paper_execution::PaperSettlementStatus> {
        self.venue().paper_settlement_status()
    }
    fn record_paper_settlement(&self) {
        self.venue().record_paper_settlement()
    }
    fn on_simulation_market(
        &mut self,
        event: &MarketEvent,
        received_at_ms: i64,
    ) -> Result<(), String> {
        self.venue()
            .on_simulation_market(event, received_at_ms)
            .map_err(|e| format!("{e:?}"))
    }
    fn process_internal_events(&mut self, time: i64) -> Result<(), String> {
        self.venue()
            .process_internal_events(time)
            .map_err(|e| format!("{e:?}"))?;
        self.drain_venue_user_events(true)
            .map_err(|e| format!("{e:?}"))
    }
    fn advance_time(&mut self, time: i64) -> Result<(), String> {
        self.advance_time(time).map_err(|e| format!("{e:?}"))
    }
    fn next_internal_time(&self) -> Option<i64> {
        self.next_internal_time()
    }
    fn now_ms(&self) -> Option<i64> {
        self.now_ms()
    }
    fn pending_scheduled(&self) -> Vec<crate::bitbank_bot::ScheduledEventInfo> {
        self.pending_scheduled()
    }
    fn handler_pending(&self) -> bool {
        self.handler_pending()
    }
    fn pending_delivery_count(&self) -> usize {
        self.pending_delivery_count()
    }
    fn stop_pending_handler(&mut self) {
        self.stop_pending_handler()
    }
    fn enqueue_simulation_delivery(
        &mut self,
        time: i64,
        id: Option<InputId>,
        market_id: Option<u64>,
        event: BotEvent<Self::CustomEvent>,
        recovery: bool,
    ) -> Result<(), String> {
        self.enqueue_simulation_delivery(time, id, market_id, event, recovery)
            .map_err(|e| format!("{e:?}"))
    }
    async fn tick(&mut self, time: i64) -> Result<(), String> {
        if self.next_internal_time().is_some_and(|t| t <= time) {
            self.process_next_internal(true)
                .await
                .map_err(|e| format!("{e:?}"))
        } else {
            self.poll_replay().await.map_err(|e| format!("{e:?}"))
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SimulationConfig {
    pub lookahead_ms: i64,
}
impl Default for SimulationConfig {
    fn default() -> Self {
        Self {
            lookahead_ms: 10_000,
        }
    }
}
impl SimulationConfig {
    pub fn validate(self) -> Result<Self, PaperExecutionError> {
        if self.lookahead_ms < 0 {
            Err(PaperExecutionError::InvalidClock)
        } else {
            Ok(self)
        }
    }
    pub fn progress_limit(self, received_through_ms: i64) -> Result<i64, PaperExecutionError> {
        self.validate()?;
        received_through_ms
            .checked_sub(self.lookahead_ms)
            .ok_or(PaperExecutionError::InvalidClock)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SimulationReport {
    pub config: SimulationConfig,
    pub received_through_ms: Option<i64>,
    pub evaluated_through_ms: Option<i64>,
    pub pending_market_events: usize,
    pub pending_deliveries: usize,
    pub issues: Vec<String>,
}

#[derive(Clone)]
enum MarketInput {
    Compiled(Result<Option<Arc<MarketEvent>>, String>),
    Raw {
        stream: String,
        pair: String,
        message: BitbankInboundMessage,
    },
    Event(MarketEvent),
}
#[derive(Clone)]
struct InternalMarket {
    source_span: tracing::Span,
    input_sequence: u64,
    id: Option<InputId>,
    received_at_ms: i64,
    exchange_at_ms: i64,
    input: MarketInput,
}
// market_sequenceがキーの末尾にあるため、同一時刻・同一取引所sequenceでも一意。
#[derive(Clone)]
struct MarketEntry {
    key: (i64, u64, u64),
    event: InternalMarket,
}
impl PartialEq for MarketEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for MarketEntry {}
impl PartialOrd for MarketEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MarketEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

#[derive(Clone)]
struct Delivery<C> {
    received_at_ms: i64,
    source_span: tracing::Span,
    id: Option<InputId>,
    event: BotEvent<C>,
}

/// 戦略・口座に依存しない入力処理を事前計算した結果。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedAdmission {
    sequence: u64,
    market_sequence: u64,
    last_receipt_ms: Option<i64>,
    markets: std::ops::Range<usize>,
    deliveries: std::ops::Range<usize>,
    issues: std::ops::Range<usize>,
    error: Option<String>,
}

/// 入力ごとの小さなVecの代わりに、イベント本体をまとめて保持する。
pub(crate) struct PreparedEvents<C> {
    pub admissions: Vec<Option<PreparedAdmission>>,
    markets: Vec<MarketEntry>,
    deliveries: Vec<((i64, u64), Delivery<C>)>,
    issues: Vec<String>,
}
impl<C> PreparedEvents<C> {
    #[cfg(test)]
    pub(crate) fn compiled_signature(
        &self,
    ) -> Vec<((i64, u64, u64), Result<Option<MarketEvent>, String>)> {
        let mut values: Vec<_> = self
            .markets
            .iter()
            .map(|m| match &m.event.input {
                MarketInput::Compiled(event) => (
                    m.key,
                    event
                        .as_ref()
                        .map(|e| e.as_deref().cloned())
                        .map_err(Clone::clone),
                ),
                _ => panic!("uncompiled market"),
            })
            .collect();
        values.sort_by_key(|v| v.0);
        values
    }
    pub(crate) fn market_keys(&self) -> impl Iterator<Item = (usize, (i64, u64, u64))> + '_ {
        self.markets.iter().enumerate().map(|(i, m)| (i, m.key))
    }
    pub fn new(capacity: usize) -> Self {
        Self {
            admissions: Vec::with_capacity(capacity),
            markets: Vec::with_capacity(capacity),
            deliveries: Vec::with_capacity(capacity),
            issues: Vec::new(),
        }
    }
}
#[derive(Default)]
struct InternalBook {
    converter: Option<BitbankMarketEventConverter>,
    last_sequence: Option<u64>,
    initialized: bool,
}

/// 受信済み先読み入力を保持する。戦略からは所有せず、実行基盤だけが操作する。
/// `admit_*` を全て済ませてから、その受信範囲の `advance_to` を呼ぶ。
pub struct SimulationDriver<C> {
    config: SimulationConfig,
    time_model: PaperTimeModel,
    sequence: u64,
    market_sequence: u64,
    last_receipt_ms: Option<i64>,
    realtime_paper: bool,
    // 時計ずれで配送を遅らせても、後続入力が追い越さないようにする。
    delivery_floor_ms: i64,
    markets: BinaryHeap<Reverse<MarketEntry>>,
    // sequence()が受信時刻の逆行を拒否するため、配送は末尾追加・先頭取り出しでよい。
    deliveries: VecDeque<((i64, u64), Delivery<C>)>,
    strategy_books: BTreeMap<(String, String), BitbankMarketEventConverter>,
    books: BTreeMap<(String, String), InternalBook>,
    seen_books: BTreeMap<(String, String, bool, u64), String>,
    seen_trades: BTreeMap<(String, i64), MarketTrade>,
    report: SimulationReport,
    reported_issues: usize,
    market_ids: BTreeMap<u64, u64>,
}
impl<C: Send + 'static> SimulationDriver<C> {
    pub(crate) fn take_admission(
        &mut self,
        result: Result<(), String>,
        events: &mut PreparedEvents<C>,
    ) -> PreparedAdmission {
        let markets_start = events.markets.len();
        let deliveries_start = events.deliveries.len();
        let issues_start = events.issues.len();
        events
            .markets
            .extend(self.markets.drain().map(|Reverse(entry)| entry));
        events.deliveries.extend(self.deliveries.drain(..));
        events.issues.append(&mut self.report.issues);
        PreparedAdmission {
            sequence: self.sequence,
            market_sequence: self.market_sequence,
            last_receipt_ms: self.last_receipt_ms,
            markets: markets_start..events.markets.len(),
            deliveries: deliveries_start..events.deliveries.len(),
            issues: issues_start..events.issues.len(),
            error: result.err(),
        }
    }
    pub(crate) fn compile_market_at(&mut self, events: &mut PreparedEvents<C>, index: usize) {
        let input = &mut events.markets[index].event.input;
        let raw = std::mem::replace(input, MarketInput::Compiled(Ok(None)));
        *input = MarketInput::Compiled(self.convert_internal(raw).map(|e| e.map(Arc::new)));
    }
    pub(crate) fn compile_markets(&mut self, events: &mut PreparedEvents<C>) {
        let mut order: Vec<_> = (0..events.markets.len()).collect();
        order.sort_unstable_by_key(|&index| events.markets[index].key);
        for index in order {
            self.compile_market_at(events, index);
        }
    }
    pub(crate) fn admit_prepared(
        &mut self,
        admission: &PreparedAdmission,
        events: &PreparedEvents<C>,
    ) -> Result<(), String>
    where
        C: Clone,
    {
        self.sequence = admission.sequence;
        self.market_sequence = admission.market_sequence;
        self.last_receipt_ms = admission.last_receipt_ms;
        for entry in &events.markets[admission.markets.clone()] {
            self.markets.push(Reverse(entry.clone()));
        }
        self.deliveries.extend(
            events.deliveries[admission.deliveries.clone()]
                .iter()
                .cloned(),
        );
        for issue in &events.issues[admission.issues.clone()] {
            self.mark_incomplete(issue.clone());
        }
        admission.error.clone().map_or(Ok(()), Err)
    }
    pub fn new(
        config: SimulationConfig,
        time_model: PaperTimeModel,
    ) -> Result<Self, PaperExecutionError> {
        config.validate()?;
        Ok(Self {
            config,
            time_model,
            sequence: 0,
            market_sequence: 0,
            last_receipt_ms: None,
            realtime_paper: false,
            delivery_floor_ms: i64::MIN,
            markets: BinaryHeap::new(),
            deliveries: VecDeque::new(),
            strategy_books: BTreeMap::new(),
            books: BTreeMap::new(),
            seen_books: BTreeMap::new(),
            seen_trades: BTreeMap::new(),
            reported_issues: 0,
            market_ids: BTreeMap::new(),
            report: SimulationReport {
                config,
                ..Default::default()
            },
        })
    }
    /// リアルタイム paper では、最大100msの正方向の時計ずれを許容する。
    /// 発生時刻は維持し、戦略への配信を発生時刻まで遅らせる。
    pub(crate) fn new_realtime_paper(
        config: SimulationConfig,
        time_model: PaperTimeModel,
    ) -> Result<Self, PaperExecutionError> {
        let mut driver = Self::new(config, time_model)?;
        driver.realtime_paper = true;
        Ok(driver)
    }

    pub fn report(&self) -> SimulationReport {
        SimulationReport {
            pending_market_events: self.markets.len(),
            pending_deliveries: self.deliveries.len(),
            ..self.report.clone()
        }
    }
    pub fn mark_incomplete(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if !self.report.issues.contains(&reason) {
            tracing::warn!(
                event = "simulation_incomplete",
                reason_code = crate::telemetry::simulation_reason(&reason),
                action = "invalidate_evaluation",
                issue_count = self.report.issues.len() + 1
            );
            self.report.issues.push(reason);
        }
    }
    fn sequence(&mut self, received: i64) -> Result<u64, String> {
        if self.last_receipt_ms.is_some_and(|t| received < t) {
            return Err("received time reversed".into());
        }
        self.last_receipt_ms = Some(received);
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("input sequence overflow")?;
        Ok(self.sequence)
    }
    fn market(
        &mut self,
        received: i64,
        exchange: i64,
        order: u64,
        id: Option<InputId>,
        input: MarketInput,
    ) -> Result<(), String> {
        let at = self
            .time_model
            .exchange_to_local_ms(exchange)
            .map_err(|e| format!("{e:?}"))?;
        let future_ms = i128::from(at) - i128::from(received);
        if future_ms > 0 && (!self.realtime_paper || future_ms > 100) {
            let PaperTimeModel::FixedOffset {
                exchange_minus_local_ms,
            } = self.time_model;
            return Err(format!(
                "market occurrence is after receipt; check clock offset (exchange_at_ms={exchange}, received_at_ms={received}, exchange_minus_local_ms={exchange_minus_local_ms}, future_ms={future_ms})"
            ));
        }
        if -future_ms > i128::from(self.config.lookahead_ms) {
            return Err("market exceeded simulation lookahead".into());
        }
        if self.report.evaluated_through_ms.is_some_and(|t| at <= t) {
            return Err("unknown market event arrived behind simulation boundary".into());
        }
        self.market_sequence = self
            .market_sequence
            .checked_add(1)
            .ok_or("market sequence overflow")?;
        if future_ms > 0 {
            self.delivery_floor_ms = self.delivery_floor_ms.max(at);
        }
        self.markets.push(Reverse(MarketEntry {
            key: (at, order, self.market_sequence),
            event: InternalMarket {
                source_span: tracing::Span::current(),
                input_sequence: self.sequence,
                id,
                received_at_ms: received,
                exchange_at_ms: exchange,
                input,
            },
        }));
        Ok(())
    }
    /// 生のbitbank板を別々のconverterへ渡す。streamは接続世代を含む識別子。
    pub fn admit_bitbank(
        &mut self,
        received: i64,
        id: Option<InputId>,
        stream: String,
        pair: String,
        message: BitbankInboundMessage,
    ) -> Result<(), String> {
        let result = self.admit_bitbank_inner(received, id, stream, pair, message);
        if let Err(error) = &result {
            self.mark_incomplete(error.clone());
        }
        result
    }
    pub fn admit_event(
        &mut self,
        received: i64,
        id: Option<InputId>,
        event: BotEvent<C>,
    ) -> Result<(), String> {
        let result = self.admit_event_inner(received, id, event);
        if let Err(error) = &result {
            self.mark_incomplete(error.clone());
        }
        result
    }
    fn admit_bitbank_inner(
        &mut self,
        received: i64,
        id: Option<InputId>,
        stream: String,
        pair: String,
        message: BitbankInboundMessage,
    ) -> Result<(), String> {
        let seq = self.sequence(received)?;
        let (exchange, book_seq, whole) = match &message {
            BitbankInboundMessage::DepthWhole(v) => (
                v.timestamp,
                Some(v.sequenceId.parse::<u64>().map_err(|e| e.to_string())?),
                true,
            ),
            BitbankInboundMessage::DepthDiff(v) => (
                v.t,
                Some(v.s.parse::<u64>().map_err(|e| e.to_string())?),
                false,
            ),
            BitbankInboundMessage::Ticker(v) => (
                v.timestamp.as_i64().ok_or("invalid ticker timestamp")?,
                None,
                false,
            ),
            BitbankInboundMessage::CircuitBreakInfo(v) => (
                v.timestamp
                    .as_i64()
                    .ok_or("invalid market mode timestamp")?,
                None,
                false,
            ),
            BitbankInboundMessage::Transactions(_) => (0, None, false),
            BitbankInboundMessage::DepthGap
            | BitbankInboundMessage::MarketModeGap
            | BitbankInboundMessage::TradeGap => {
                return Err("Bitbank WebSocket input gap".into());
            }
        };
        if let Some(book_seq) = book_seq {
            let key = (stream.clone(), pair.clone(), whole, book_seq);
            let content = format!("{message:?}");
            if let Some(previous) = self.seen_books.get(&key) {
                return if previous == &content {
                    Ok(())
                } else {
                    Err("conflicting book sequence".into())
                };
            }
            self.seen_books.insert(key, content);
        }
        // このconverterは戦略向け。先読み中に生成しても配送時刻まで公開しない。
        let event = self
            .strategy_books
            .entry((stream.clone(), pair.clone()))
            .or_insert_with(|| BitbankMarketEventConverter::new(pair.clone()))
            .convert(message.clone())
            .map_err(|e| format!("{e:?}"))?;
        match message {
            BitbankInboundMessage::Transactions(trades) => {
                for trade in trades {
                    let trade = MarketTrade::try_from(trade).map_err(|e| format!("{e:?}"))?;
                    self.admit_trade(received, id.clone(), pair.clone(), trade)?;
                }
            }
            message => self.market(
                received,
                exchange,
                book_seq.unwrap_or(seq),
                id.clone(),
                MarketInput::Raw {
                    stream,
                    pair,
                    message,
                },
            )?,
        }
        if let Some(event) = event {
            self.deliveries.push_back((
                (received.max(self.delivery_floor_ms), seq),
                Delivery {
                    received_at_ms: received,
                    source_span: tracing::Span::current(),
                    id,
                    event: BotEvent::Market(event),
                },
            ));
        }
        Ok(())
    }
    fn admit_trade(
        &mut self,
        received: i64,
        id: Option<InputId>,
        pair: String,
        trade: MarketTrade,
    ) -> Result<(), String> {
        let key = (pair.clone(), trade.transaction_id);
        if let Some(old) = self.seen_trades.get(&key) {
            return if old == &trade {
                Ok(())
            } else {
                Err("conflicting transaction ID".into())
            };
        }
        self.seen_trades.insert(key, trade.clone());
        // 複数約定は同じ入力sequenceを共有するため、transaction IDをtie-breakへ使う。
        let order = u64::try_from(trade.transaction_id).map_err(|_| "negative transaction ID")?;
        self.market(
            received,
            trade.executed_at,
            order,
            id,
            MarketInput::Event(MarketEvent::Transactions {
                pair,
                transactions: vec![trade],
            }),
        )
    }
    /// 外部データやカスタム入力も元の受信時刻で配送する。
    /// DepthUpdatedは独立snapshotとしてのみ利用する。生差分はadmit_bitbankを使用する。
    fn admit_event_inner(
        &mut self,
        received: i64,
        id: Option<InputId>,
        event: BotEvent<C>,
    ) -> Result<(), String> {
        let seq = self.sequence(received)?;
        if let BotEvent::Market(market) = &event {
            match market {
                MarketEvent::Transactions { pair, transactions } => {
                    for trade in transactions {
                        self.admit_trade(received, id.clone(), pair.clone(), trade.clone())?;
                    }
                }
                _ => {
                    let exchange = match market {
                        MarketEvent::DepthUpdated { depth, .. } => depth.last_timestamp(),
                        MarketEvent::Ticker { ticker, .. } => ticker
                            .timestamp
                            .as_i64()
                            .ok_or("invalid ticker timestamp")?,
                        MarketEvent::CircuitBreakInfo { info, .. } => {
                            info.timestamp.as_i64().ok_or("invalid mode timestamp")?
                        }
                        MarketEvent::MarketModeUnavailable { .. }
                        | MarketEvent::TradeStreamIncomplete { .. } => {
                            return Err("Bitbank WebSocket input gap".into());
                        }
                        _ => unreachable!(),
                    };
                    self.market(
                        received,
                        exchange,
                        seq,
                        id.clone(),
                        MarketInput::Event(market.clone()),
                    )?;
                }
            }
        }
        self.deliveries.push_back((
            (received.max(self.delivery_floor_ms), seq),
            Delivery {
                received_at_ms: received,
                source_span: tracing::Span::current(),
                id,
                event,
            },
        ));
        Ok(())
    }
    fn convert_internal(&mut self, input: MarketInput) -> Result<Option<MarketEvent>, String> {
        match input {
            MarketInput::Compiled(_) => unreachable!("compiled inputs are already converted"),
            MarketInput::Event(event) => Ok(Some(event)),
            MarketInput::Raw {
                stream,
                pair,
                message,
            } => {
                let book = self.books.entry((stream, pair.clone())).or_default();
                let sequence = match &message {
                    BitbankInboundMessage::DepthWhole(v) => {
                        Some(v.sequenceId.parse::<u64>().map_err(|e| e.to_string())?)
                    }
                    BitbankInboundMessage::DepthDiff(v) => {
                        Some(v.s.parse::<u64>().map_err(|e| e.to_string())?)
                    }
                    _ => None,
                };
                if let Some(sequence) = sequence {
                    if book.last_sequence.is_some_and(|s| sequence < s) {
                        return Err("book sequence contradicts exchange timestamp order".into());
                    }
                    book.last_sequence = Some(sequence);
                    if matches!(message, BitbankInboundMessage::DepthWhole(_)) {
                        book.initialized = true;
                    }
                    if !book.initialized {
                        // snapshot以前の差分を保持して後から遡及適用しない。
                        return Ok(Some(MarketEvent::DepthUpdated {
                            pair,
                            depth: MarketDepthSnapshot::empty(),
                        }));
                    }
                }
                book.converter
                    .get_or_insert_with(|| BitbankMarketEventConverter::new(pair))
                    .convert(message)
                    .map_err(|e| format!("{e:?}"))
            }
        }
    }
    /// 入力を受信済みの範囲だけ進める。Paperもbacktestもこの関数を使用する。
    pub async fn advance_to<S: BotStrategy<V, CustomEvent = C>, V: TradingVenue>(
        &mut self,
        runner: &mut BotRunner<S, V>,
        received_through: i64,
        end: Option<i64>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        self.advance_runtime(runner, received_through, end, cancel)
            .await
    }
    pub(crate) async fn advance_runtime<R: ReplayRuntime<CustomEvent = C>>(
        &mut self,
        runner: &mut R,
        received_through: i64,
        end: Option<i64>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        for issue in &self.report.issues[self.reported_issues..] {
            runner.mark_market_incomplete(issue);
        }
        self.reported_issues = self.report.issues.len();
        let mut limit = self
            .config
            .progress_limit(received_through)
            .map_err(|e| format!("{e:?}"))?;
        if let Some(end) = end {
            limit = limit.min(end);
        }
        if self.report.evaluated_through_ms.is_some_and(|t| limit < t) {
            return Err("simulation limit reversed".into());
        }
        loop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("simulation interrupted".into());
            }
            let next = self
                .markets
                .peek()
                .map(|Reverse(entry)| entry.key.0)
                .into_iter()
                .chain(self.deliveries.front().map(|(k, _)| k.0))
                .chain(runner.next_internal_time())
                .min();
            let Some(time) = next.filter(|t| *t <= limit) else {
                break;
            };
            runner.advance_time(time)?;
            while self
                .markets
                .peek()
                .is_some_and(|Reverse(entry)| entry.key.0 == time)
            {
                let Reverse(MarketEntry { event: entry, .. }) = self.markets.pop().unwrap();
                let market_id = runner.recorder().map(|recorder| {
                    if self
                        .deliveries
                        .binary_search_by_key(&entry.input_sequence, |(key, _)| key.1)
                        .is_ok()
                    {
                        *self
                            .market_ids
                            .entry(entry.input_sequence)
                            .or_insert_with(|| recorder.next_id())
                    } else {
                        recorder.next_id()
                    }
                });
                let context = crate::execution_recording::RecordingContext {
                    market_event_id: market_id,
                    event_time_ms: Some(time),
                    input_id: entry.id.clone(),
                    ..Default::default()
                };
                if let Some(recorder) = runner.recorder() {
                    crate::execution_recording::sync_scope(context.clone(), || {
                        recorder.record_lazy("simulation_market", || serde_json::json!({
                        "received_at_ms":entry.received_at_ms,"exchange_at_ms":entry.exchange_at_ms,"simulation_local_ms":time,"input_id":entry.id
                    }))
                    });
                }
                let (compiled, raw) = match entry.input {
                    MarketInput::Compiled(event) => (event?, None),
                    input => (
                        None,
                        entry
                            .source_span
                            .in_scope(|| self.convert_internal(input))?,
                    ),
                };
                if let Some(event) = compiled.as_deref().or(raw.as_ref()) {
                    crate::execution_recording::sync_scope(context, || {
                        runner.on_simulation_market(event, entry.received_at_ms)
                    })?;
                }
            }
            runner.process_internal_events(time)?;
            while self.deliveries.front().is_some_and(|(k, _)| k.0 == time) {
                let ((_, sequence), entry) = self.deliveries.pop_front().unwrap();
                let market_id = if matches!(entry.event, BotEvent::Market(_)) {
                    self.market_ids
                        .remove(&sequence)
                        .or_else(|| runner.recorder().map(|r| r.next_id()))
                } else {
                    None
                };
                entry.source_span.in_scope(|| {
                    runner.enqueue_simulation_delivery(
                        entry.received_at_ms,
                        entry.id,
                        market_id,
                        entry.event,
                        true,
                    )
                })?;
            }
            // process_next_internalは予約イベントも処理する。市場・口座処理は上で完了済み。
            runner.tick(time).await?;
            self.report.evaluated_through_ms = Some(time);
        }
        if runner.now_ms().is_some_and(|t| t <= limit) {
            runner.advance_time(limit)?;
            runner.process_internal_events(limit)?;
            self.report.evaluated_through_ms = Some(limit);
        }
        self.report.received_through_ms = Some(received_through);
        Ok(())
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn entry(key: (i64, u64, u64)) -> MarketEntry {
        MarketEntry {
            key,
            event: InternalMarket {
                source_span: tracing::Span::current(),
                input_sequence: key.2,
                id: None,
                received_at_ms: key.2 as i64,
                exchange_at_ms: key.0,
                input: MarketInput::Compiled(Ok(None)),
            },
        }
    }

    fn depth_at(exchange_ms: i64) -> BotEvent<()> {
        BotEvent::Market(MarketEvent::DepthUpdated {
            pair: "btc_jpy".into(),
            depth: crate::market_event::MarketDepthSnapshot::new(
                [(101.into(), 1.into())].into(),
                [(100.into(), 1.into())].into(),
                exchange_ms,
            ),
        })
    }

    #[test]
    fn realtime_future_event_preserves_occurrence_receipt_and_delivery_order() {
        let config = SimulationConfig { lookahead_ms: 10 };
        let offset = PaperTimeModel::FixedOffset {
            exchange_minus_local_ms: 25,
        };
        let mut driver = SimulationDriver::new_realtime_paper(config, offset).unwrap();
        driver.admit_event(1000, None, depth_at(1125)).unwrap();
        driver
            .admit_event(1001, None, BotEvent::Custom(()))
            .unwrap();
        let Reverse(market) = driver.markets.peek().unwrap();
        assert_eq!(market.key.0, 1100);
        assert_eq!(market.event.exchange_at_ms, 1125);
        assert_eq!(market.event.received_at_ms, 1000);
        assert_eq!(driver.deliveries[0].0, (1100, 1));
        assert_eq!(driver.deliveries[0].1.received_at_ms, 1000);
        assert_eq!(driver.deliveries[1].0, (1100, 2));
        assert_eq!(driver.deliveries[1].1.received_at_ms, 1001);
        assert!(driver.report().issues.is_empty());

        let error = driver.admit_event(1002, None, depth_at(1128)).unwrap_err();
        for part in [
            "exchange_at_ms=1128",
            "received_at_ms=1002",
            "exchange_minus_local_ms=25",
            "future_ms=101",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(driver.report().issues, [error]);
        assert_eq!(driver.markets.len(), 1);
        assert_eq!(driver.deliveries.len(), 2);
    }

    #[test]
    fn clock_skew_tolerance_keeps_lookahead_and_sealed_boundary() {
        let config = SimulationConfig { lookahead_ms: 10 };
        let mut replay = SimulationDriver::new(config, PaperTimeModel::default()).unwrap();
        assert!(
            replay
                .admit_event(100, None, depth_at(101))
                .unwrap_err()
                .contains("future_ms=1")
        );
        let mut realtime =
            SimulationDriver::new_realtime_paper(config, PaperTimeModel::default()).unwrap();
        assert_eq!(
            realtime.admit_event(100, None, depth_at(89)).unwrap_err(),
            "market exceeded simulation lookahead"
        );
        realtime.report.evaluated_through_ms = Some(101);
        assert_eq!(
            realtime.admit_event(100, None, depth_at(101)).unwrap_err(),
            "unknown market event arrived behind simulation boundary"
        );
    }

    #[test]
    fn market_heap_preserves_timestamp_and_sequence_order() {
        let mut queue = BinaryHeap::new();
        let mut reference = BTreeMap::new();
        let mut random = 123_u64;
        for sequence in 0..4000 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            // 同時刻、同一取引所sequence、逆順に到着する発生時刻を混ぜる。
            let key = ((random % 31) as i64 - 15, random % 7, sequence);
            queue.push(Reverse(entry(key)));
            reference.insert(key, sequence as i64);
            if random & 3 != 0 {
                let (key, received) = reference.pop_first().unwrap();
                let actual = queue.pop().unwrap().0;
                assert_eq!((actual.key, actual.event.received_at_ms), (key, received));
            }
            assert_eq!(
                queue
                    .peek()
                    .map(|Reverse(entry): &Reverse<MarketEntry>| entry.key.0),
                reference.first_key_value().map(|(key, _)| key.0)
            );
            assert_eq!(queue.len(), reference.len());
        }
        while let Some((key, received)) = reference.pop_first() {
            let actual = queue.pop().unwrap().0;
            assert_eq!((actual.key, actual.event.received_at_ms), (key, received));
        }
        assert!(queue.pop().is_none());
        assert_eq!(
            queue
                .peek()
                .map(|Reverse(entry): &Reverse<MarketEntry>| entry.key.0),
            None
        );
    }
}

mod stored;
pub(crate) use stored::StoredEvents;
