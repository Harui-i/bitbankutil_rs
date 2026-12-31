//! 注文の取引所有効化と、ローカルへの応答・通知を駆動する。
use super::*;
use std::task::Waker;
use tokio::sync::oneshot;
mod model;
mod owned;
mod query;
mod stall;
mod worker;
pub use model::{
    AdaptiveMinuteStallConfig, DeterministicRng, LatencyDistribution, MinuteStallModel,
    MinuteStallWindow, PaperCancellationLatency, PaperLatencyConfig, PaperOperationLatency,
    WeightedLatencyDistribution, WorkerPoolConfig,
};
use query::{Endpoint, QueryEvent};
pub use stall::{DepthStallEstimator, apply_minute_stall};
pub use worker::PostWorkerPool;

const PLACE_STREAM_TAG: u64 = 0x504C_4143;
const CANCEL_STREAM_TAG: u64 = 0x4341_4E43;
const ORDERS_QUERY_STREAM_TAG: u64 = 0x4F52_4452;
const BALANCES_QUERY_STREAM_TAG: u64 = 0x4241_4C43;
const NOTIFICATION_STREAM_TAG: u64 = 0x4E4F_5449;
const WORKER_STREAM_TAG: u64 = 0x574F_524B;

#[derive(Debug)]
enum Internal {
    Query(QueryEvent),
    Place {
        id: u64,
        order: DesiredLimitOrder,
        requested_without_book: bool,
        response_at: i64,
        response_delay: i64,
        entry_delay_ms: i64,
        stalled: bool,
        worker_collision: bool,
        worker_slot: Option<usize>,
        worker_predecessor: Option<u64>,
        worker_handover_ms: Option<i64>,
        reply: Reply<PlacedOrder>,
    },
    CancelPrecheck {
        id: u64,
        pair: String,
        orders: Vec<OrderId>,
        full_entry: i64,
        full_response_at: i64,
        response_delay: i64,
        full_entry_delay_ms: i64,
        fast_entry_delay_ms: i64,
        fast_response_delay: i64,
        worker_slot: Option<usize>,
        worker_predecessor: Option<u64>,
        worker_handover_ms: Option<i64>,
        worker_collision: bool,
        stalled: bool,
        reply: Reply<CancelOrdersResult>,
    },
    Cancel {
        id: u64,
        pair: String,
        orders: Vec<OrderId>,
        response_at: i64,
        response_delay: i64,
        fast_response_delay: Option<i64>,
        worker_slot: Option<usize>,
        worker_predecessor: Option<u64>,
        worker_handover_ms: Option<i64>,
        entry_delay_ms: i64,
        stalled: bool,
        worker_collision: bool,
        reply: Reply<CancelOrdersResult>,
    },
    PlaceResponse {
        id: u64,
        result: Result<PlacedOrder, TradingVenueError>,
        worker_slot: Option<usize>,
        reply: Reply<PlacedOrder>,
    },
    CancelResponse {
        id: u64,
        result: Result<CancelOrdersResult, TradingVenueError>,
        worker_slot: Option<usize>,
        reply: Reply<CancelOrdersResult>,
    },
    Publish {
        id: u64,
        snapshot: AccountSnapshot,
    },
    UserNotify {
        events: Vec<UserEvent>,
    },
}

#[derive(Debug)]
struct ScheduledInternal {
    context: crate::execution_recording::RecordingContext,
    event: Internal,
}

#[derive(Debug)]
enum PendingOperation {
    Place {
        id: u64,
        requested: i64,
        effective: i64,
        exchange: Option<i64>,
        response: i64,
        order: DesiredLimitOrder,
        accepted: Option<Option<OrderId>>,
        entry_delay_ms: i64,
        response_delay_ms: i64,
        stalled: bool,
        worker_collision: bool,
    },
    Cancel {
        id: u64,
        requested: i64,
        effective: i64,
        exchange: Option<i64>,
        response: i64,
        orders: Vec<OrderId>,
        entry_delay_ms: i64,
        response_delay_ms: i64,
        stalled: bool,
        worker_collision: bool,
        fast_empty: bool,
    },
    Query {
        id: u64,
        kind: &'static str,
        pair: Option<String>,
        requested: i64,
        sample: i64,
        response: i64,
        sampled: Option<i64>,
        entry_delay_ms: i64,
        response_delay_ms: i64,
    },
}
impl PendingOperation {
    fn json(&self) -> serde_json::Value {
        match self {
            Self::Place {
                id,
                requested,
                effective,
                exchange,
                response,
                order,
                accepted,
                entry_delay_ms,
                response_delay_ms,
                stalled,
                worker_collision,
            } => {
                let mut value = serde_json::json!({"id":id,"kind":"place","requested_at_ms":requested,"effective_local_ms":effective,"effective_exchange_ms":exchange,"response_at_ms":response,"order":order,"entry_delay_ms":entry_delay_ms,"response_delay_ms":response_delay_ms,"stalled":stalled,"worker_collision":worker_collision,"fast_empty":false});
                if let Some(accepted) = accepted {
                    value["order_id"] = serde_json::json!(accepted);
                    value["phase"] = serde_json::json!("awaiting_response");
                }
                value
            }
            Self::Cancel {
                id,
                requested,
                effective,
                exchange,
                response,
                orders,
                entry_delay_ms,
                response_delay_ms,
                stalled,
                worker_collision,
                fast_empty,
            } => {
                serde_json::json!({"id":id,"kind":"cancel","requested_at_ms":requested,"effective_local_ms":effective,"effective_exchange_ms":exchange,"response_at_ms":response,"orders":orders,"entry_delay_ms":entry_delay_ms,"response_delay_ms":response_delay_ms,"stalled":stalled,"worker_collision":worker_collision,"fast_empty":fast_empty})
            }
            Self::Query {
                id,
                kind,
                pair,
                requested,
                sample,
                response,
                sampled,
                entry_delay_ms,
                response_delay_ms,
            } => {
                let mut value = serde_json::json!({"id":id,"kind":kind,"pair":pair,"requested_at_ms":requested,"sample_at_ms":sample,"response_at_ms":response,"entry_delay_ms":entry_delay_ms,"response_delay_ms":response_delay_ms,"stalled":false,"worker_collision":false,"fast_empty":false,"phase":if sampled.is_some(){"awaiting_response"}else{"awaiting_sample"}});
                if let Some(sampled) = sampled {
                    value["sampled_at_ms"] = serde_json::json!(sampled);
                }
                value
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct State {
    latency: PaperLatencyConfig,
    simulation: crate::simulation::SimulationConfig,
    simulation_active: bool,
    local: AccountSnapshot,
    events: BTreeMap<(i64, u8, u64), ScheduledInternal>,
    sequence: u64,
    operation: u64,
    operations: BTreeMap<u64, PendingOperation>,
    completed: VecDeque<Completion>,
    /// ローカル口座は取引所の状態遷移の一貫したprefixを通知する。
    publication_floor: i64,
    user_events_enabled: bool,
    user_notification_floor: i64,
    ready_user_events: VecDeque<(i64, UserEvent)>,
    waker: Option<Waker>,
    worker_running: bool,
    managed_replay: bool,
    notify: Arc<tokio::sync::Notify>,
    place_seq: u64,
    cancel_seq: u64,
    orders_query_seq: u64,
    balances_query_seq: u64,
    notification_seq: u64,
    worker_seq: u64,
    stall_estimator: Option<DepthStallEstimator>,
    worker_pool: Option<PostWorkerPool>,
}

impl State {
    fn new(engine: &PaperExecutionEngine, latency: PaperLatencyConfig) -> Self {
        let stall_estimator = match &latency.minute_stall {
            MinuteStallModel::Adaptive(config) => Some(DepthStallEstimator::new(config.clone())),
            MinuteStallModel::None | MinuteStallModel::Fixed(_) => None,
        };
        let worker_pool = latency.post_worker_pool.as_ref().map(PostWorkerPool::new);
        Self {
            latency,
            simulation: Default::default(),
            simulation_active: false,
            local: snapshot(engine),
            events: BTreeMap::new(),
            sequence: 0,
            operation: 0,
            operations: BTreeMap::new(),
            completed: VecDeque::new(),
            publication_floor: i64::MIN,
            user_events_enabled: false,
            user_notification_floor: i64::MIN,
            ready_user_events: VecDeque::new(),
            waker: None,
            worker_running: false,
            managed_replay: false,
            notify: Arc::new(tokio::sync::Notify::new()),
            place_seq: 0,
            cancel_seq: 0,
            orders_query_seq: 0,
            balances_query_seq: 0,
            notification_seq: 0,
            worker_seq: 0,
            stall_estimator,
            worker_pool,
        }
    }
    fn stall_window(&self) -> Option<MinuteStallWindow> {
        match &self.latency.minute_stall {
            MinuteStallModel::None => None,
            MinuteStallModel::Fixed(window) => Some(*window),
            MinuteStallModel::Adaptive(_) => self
                .stall_estimator
                .as_ref()
                .and_then(DepthStallEstimator::current_window),
        }
    }
    fn observe_depth(&mut self, exchange_ms: i64, is_diff: bool) {
        if let Some(estimator) = &mut self.stall_estimator {
            estimator.observe(exchange_ms, is_diff);
        }
    }
    fn sample_notification_delay(&mut self) -> Result<i64, TradingVenueError> {
        let counter = next_counter(&mut self.notification_seq)?;
        let mut rng =
            DeterministicRng::for_stream(self.latency.seed, NOTIFICATION_STREAM_TAG, counter);
        Ok(self.latency.notification.sample(&mut rng))
    }
    fn pending_notification_count(&self) -> usize {
        self.events
            .values()
            .filter(|v| {
                matches!(
                    v.event,
                    Internal::Publish { .. } | Internal::UserNotify { .. }
                )
            })
            .count()
            + self.ready_user_events.len()
    }
    fn settlement_status(&self, engine: &PaperExecutionEngine) -> PaperSettlementStatus {
        let mut status = engine.settlement_status();
        status.latency_model = self.latency.clone();
        status.simulation = self.simulation_active.then_some(self.simulation);
        status.pending_operation_details = self
            .operations
            .values()
            .map(PendingOperation::json)
            .collect();
        status.pending_operations = self.operations.len() + self.pending_notification_count();
        status.unsettled |= status.pending_operations > 0;
        status
    }
    fn enqueue(&mut self, at: i64, event: Internal) -> Result<(), TradingVenueError> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(TradingVenueError::Paper(PaperExecutionError::InvalidClock))?;
        self.events.insert(
            (
                at,
                match &event {
                    Internal::Place { .. }
                    | Internal::Cancel { .. }
                    | Internal::CancelPrecheck { .. } => 0,
                    Internal::Query(QueryEvent::Sample { .. }) => 1,
                    _ => 2,
                },
                self.sequence,
            ),
            ScheduledInternal {
                context: crate::execution_recording::current_context(),
                event,
            },
        );
        if let Some(w) = &self.waker {
            w.wake_by_ref();
        }
        self.notify.notify_one();
        Ok(())
    }
    fn publish(
        &mut self,
        engine: &PaperExecutionEngine,
        earliest: i64,
        id: u64,
    ) -> Result<(), TradingVenueError> {
        let at = earliest.max(self.publication_floor);
        self.publication_floor = at;
        self.enqueue(
            at,
            Internal::Publish {
                id,
                snapshot: snapshot(engine),
            },
        )
    }
    fn publish_market(
        &mut self,
        engine: &PaperExecutionEngine,
        now: i64,
    ) -> Result<(), TradingVenueError> {
        let delay = self.sample_notification_delay()?;
        let at = add(now, delay)?;
        if at <= now
            && self.publication_floor <= now
            && !self
                .events
                .values()
                .any(|v| matches!(v.event, Internal::Publish { .. }))
        {
            self.publication_floor = now;
            self.local = snapshot(engine);
            record(
                engine,
                "paper_local_state",
                || serde_json::json!({"operation_id":0,"local_ms":now,"account":self.local}),
            );
            Ok(())
        } else {
            self.publish(engine, at, 0)
        }
    }
    fn enqueue_user_events(
        &mut self,
        engine: &PaperExecutionEngine,
        now: i64,
        events: Vec<UserEvent>,
        defer_to_queue: bool,
    ) -> Result<(), TradingVenueError> {
        if !self.user_events_enabled || events.is_empty() {
            return Ok(());
        }
        let delay = self.sample_notification_delay()?;
        let at = add(now, delay)?.max(self.user_notification_floor);
        self.user_notification_floor = at;
        if !defer_to_queue
            && at <= now
            && !self
                .events
                .values()
                .any(|v| matches!(v.event, Internal::UserNotify { .. }))
        {
            self.deliver_user_events(engine, now, events);
            Ok(())
        } else {
            self.enqueue(at, Internal::UserNotify { events })
        }
    }
    fn deliver_user_events(
        &mut self,
        engine: &PaperExecutionEngine,
        local_ms: i64,
        events: Vec<UserEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        for event in events {
            record(
                engine,
                "paper_user_event",
                || serde_json::json!({"local_ms": local_ms, "event": event}),
            );
            self.ready_user_events.push_back((local_ms, event));
        }
        if let Some(w) = &self.waker {
            w.wake_by_ref();
        }
    }
}

fn snapshot(engine: &PaperExecutionEngine) -> AccountSnapshot {
    AccountSnapshot {
        open_orders: engine.open_orders(),
        balances: engine.balances(),
        query: None,
    }
}
fn local_now(engine: &PaperExecutionEngine) -> Result<i64, TradingVenueError> {
    match engine.clock {
        PaperClock::Replay { now_ms } => Ok(now_ms),
        PaperClock::Realtime => i64::try_from(crate::execution_recording::timestamp_ms())
            .map_err(|_| TradingVenueError::Paper(PaperExecutionError::InvalidClock)),
    }
}
fn add(time: i64, delay: i64) -> Result<i64, TradingVenueError> {
    time.checked_add(delay)
        .ok_or(TradingVenueError::Paper(PaperExecutionError::InvalidClock))
}
fn next_counter(counter: &mut u64) -> Result<u64, TradingVenueError> {
    *counter = counter
        .checked_add(1)
        .ok_or(TradingVenueError::Paper(PaperExecutionError::InvalidClock))?;
    Ok(*counter)
}
fn record(engine: &PaperExecutionEngine, kind: &str, data: impl FnOnce() -> serde_json::Value) {
    if let Some(r) = &engine.recorder {
        r.record_lazy(kind, data);
    }
}

fn settle_simulation(
    s: &mut State,
    e: &mut PaperExecutionEngine,
    local: i64,
) -> Result<(), TradingVenueError> {
    if !e.settlement_issues.is_empty() {
        return Ok(());
    }
    let through = e
        .config
        .time_model
        .local_to_exchange_ms(local)
        .map_err(TradingVenueError::Paper)?;
    if e.watermark_ms.is_some_and(|w| through < w) {
        return Ok(());
    }
    if e.buffered_trades.is_empty() && e.cancel_at.is_empty() {
        e.watermark_ms = Some(through);
        return Ok(());
    }
    let before = e.has_due_settlement(through).then(|| snapshot(e));
    let (_, user_events) = e
        .advance_trade_watermark_with_user_events(through, s.user_events_enabled)
        .map_err(TradingVenueError::Paper)?;
    if before.is_some_and(|before| snapshot(e) != before) {
        s.publish_market(e, local)?;
    }
    if !user_events.is_empty() {
        s.enqueue_user_events(e, local, user_events, false)?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct PaperTradingVenue {
    engine: Arc<Mutex<PaperExecutionEngine>>,
    state: Arc<Mutex<State>>,
    execution_access: bool,
}

// Debug経由でも戦略へ内部板・未通知口座を公開しない。
impl std::fmt::Debug for PaperTradingVenue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaperTradingVenue").finish_non_exhaustive()
    }
}

/// 戦略用venueには含めない、実行基盤が所有する診断窓口。
#[derive(Debug, Clone)]
pub struct PaperDiagnostics(Arc<Mutex<PaperExecutionEngine>>, Arc<Mutex<State>>);
#[derive(Debug, Clone)]
pub struct PaperDiagnosticSnapshot {
    account: AccountSnapshot,
    status: PaperSettlementStatus,
    config: PaperExecutionConfig,
    events: Vec<PaperEvent>,
}
impl PaperDiagnostics {
    pub fn snapshot(&self) -> PaperDiagnosticSnapshot {
        let state = self.1.lock().unwrap();
        let e = self.0.lock().unwrap();
        PaperDiagnosticSnapshot {
            account: snapshot(&e),
            status: state.settlement_status(&e),
            config: e.config.clone(),
            events: e.event_history.iter().cloned().collect(),
        }
    }
}
impl PaperDiagnosticSnapshot {
    pub fn balances(&self) -> Vec<BalanceSnapshot> {
        self.account.balances.clone()
    }
    pub fn open_orders(&self) -> Vec<OpenOrder> {
        self.account.open_orders.clone()
    }
    pub fn settlement_status(&self) -> PaperSettlementStatus {
        self.status.clone()
    }
    pub fn config(&self) -> &PaperExecutionConfig {
        &self.config
    }
    pub fn events(&self) -> &[PaperEvent] {
        &self.events
    }
    /// snapshot自身のイベントだけを取り出す。内部取引所の履歴は変更しない。
    pub fn drain_events(&mut self) -> Vec<PaperEvent> {
        std::mem::take(&mut self.events)
    }
}

impl PaperTradingVenue {
    /// 実行基盤が保有する読み取り専用診断ハンドルを同時に作る。
    pub fn with_diagnostics(engine: PaperExecutionEngine) -> (Self, PaperDiagnostics) {
        let venue = Self::new(engine);
        let diagnostics = PaperDiagnostics(venue.engine.clone(), venue.state.clone());
        (venue, diagnostics)
    }
    pub(crate) fn diagnostics(&self) -> Option<PaperDiagnostics> {
        self.execution_access
            .then(|| PaperDiagnostics(self.engine.clone(), self.state.clone()))
    }
    pub fn new(engine: PaperExecutionEngine) -> Self {
        Self::with_latency(engine, PaperLatencyConfig::default()).expect("zero latency is valid")
    }
    pub fn with_latency(
        mut engine: PaperExecutionEngine,
        latency: PaperLatencyConfig,
    ) -> Result<Self, PaperExecutionError> {
        latency.validate()?;
        record(&engine, "paper_latency_model", || {
            serde_json::json!({"latency":latency,
            "local_view":"ordered_notifications", "cancel_response":"acceptance_ack"})
        });
        let state = Arc::new(Mutex::new(State::new(&engine, latency)));
        engine.venue_state = Some(state.clone());
        Ok(Self {
            engine: Arc::new(Mutex::new(engine)),
            state,
            execution_access: true,
        })
    }
    /// 同じengineから作るハンドルも操作・通知キューを共有する。
    #[cfg(test)]
    pub(crate) fn from_shared(engine: Arc<Mutex<PaperExecutionEngine>>) -> Self {
        let state = {
            let mut e = engine.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = &e.venue_state {
                s.clone()
            } else {
                let s = Arc::new(Mutex::new(State::new(&e, PaperLatencyConfig::default())));
                e.venue_state = Some(s.clone());
                s
            }
        };
        Self {
            engine,
            state,
            execution_access: true,
        }
    }
    /// 診断用の取引所状態。直接の変更はローカル通知経路を迂回する。
    #[cfg(test)]
    pub(crate) fn engine(&self) -> Arc<Mutex<PaperExecutionEngine>> {
        self.engine.clone()
    }

    pub fn with_simulation_config(
        self,
        config: crate::simulation::SimulationConfig,
    ) -> Result<Self, PaperExecutionError> {
        config.validate()?;
        let mut state = self.state.lock().unwrap();
        if !self.execution_access || (state.simulation_active && state.simulation != config) {
            return Err(PaperExecutionError::InvalidClock);
        }
        state.simulation = config;
        drop(state);
        Ok(self)
    }

    pub fn latency_config(&self) -> PaperLatencyConfig {
        self.state.lock().unwrap().latency.clone()
    }

    /// Private Stream 相当の模擬ユーザーイベント（`BotEvent::User`）の push 配信を有効にする。
    ///
    /// 注文受付・約定・取消・残高変化が `PaperLatencyConfig::notification` に従って
    /// `BotRunner` / `BitbankBotBuilder` 経由で戦略へ配送される。
    /// 戦略用の `strategy_view()` から呼んでも効果はない。
    pub fn with_user_events(self) -> Self {
        if self.execution_access {
            self.state.lock().unwrap().user_events_enabled = true;
        }
        self
    }

    /// 応答・通知で既知となった口座キャッシュ。REST照会とは別の読み出し。
    /// 照会結果をこのキャッシュへ書き戻さず、古い応答による巻き戻しを防ぐ。
    /// live trading と共通の push 型通知を受け取る場合は [`Self::with_user_events`] を使用する。
    pub fn known_account_snapshot(&self) -> AccountSnapshot {
        self.state.lock().unwrap().local.clone()
    }

    pub fn pending_operations(&self) -> Vec<serde_json::Value> {
        if !self.execution_access {
            return Vec::new();
        }
        self.state
            .lock()
            .unwrap()
            .operations
            .values()
            .map(PendingOperation::json)
            .collect()
    }

    pub fn advance_trade_watermark(
        &self,
        through_ms: i64,
    ) -> Result<Vec<PaperEvent>, TradingVenueError> {
        if !self.execution_access {
            return Err(TradingVenueError::Unavailable);
        }
        let events = {
            let mut s = self
                .state
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            let mut e = self
                .engine
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            let before = e.has_due_settlement(through_ms).then(|| snapshot(&e));
            let (events, user_events) = e
                .advance_trade_watermark_with_user_events(through_ms, s.user_events_enabled)
                .map_err(TradingVenueError::Paper)?;
            let now = local_now(&e)?;
            if before.is_some_and(|before| snapshot(&e) != before) {
                s.publish_market(&e, now)?;
            }
            if !user_events.is_empty() {
                s.enqueue_user_events(&e, now, user_events, false)?;
            }
            events
        };
        self.drive_now()?;
        Ok(events)
    }

    fn drive_now(&self) -> Result<(), TradingVenueError> {
        // 管理された再生では、同msの全市場入力の後でランナーが期限を処理する。
        if self
            .state
            .lock()
            .map_err(|_| TradingVenueError::StatePoisoned)?
            .managed_replay
            && self.current_time_ms().is_some()
        {
            return Ok(());
        }
        let now = local_now(
            &*self
                .engine
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?,
        )?;
        self.process_internal_events(now)?;
        self.start_worker();
        Ok(())
    }

    fn start_worker(&self) {
        let realtime = matches!(self.engine.lock().unwrap().clock, PaperClock::Realtime);
        if !realtime {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            if s.worker_running || s.events.is_empty() {
                return;
            }
            s.worker_running = true;
        }
        let venue = self.clone();
        tokio::spawn(async move {
            let notify = venue.state.lock().unwrap().notify.clone();
            loop {
                let next = {
                    let mut s = venue.state.lock().unwrap();
                    match s.events.first_key_value() {
                        Some((key, _)) => Some(key.0),
                        None => {
                            s.worker_running = false;
                            None
                        }
                    }
                };
                let Some(next) = next else {
                    break;
                };
                let now = crate::execution_recording::timestamp_ms() as i64;
                if next > now {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis((next - now) as u64)) => {},
                        _ = notify.notified() => continue,
                    }
                }
                let now = crate::execution_recording::timestamp_ms() as i64;
                if venue.process_internal_events(now).is_err() {
                    venue.mark_market_incomplete("paper timer processing failed");
                    venue.state.lock().unwrap().worker_running = false;
                    break;
                }
            }
        });
    }

    fn submit_place(
        &self,
        order: DesiredLimitOrder,
    ) -> Result<oneshot::Receiver<Result<PlacedOrder, TradingVenueError>>, TradingVenueError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            let mut engine = self
                .engine
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            if !state.managed_replay {
                let now = local_now(&engine)?;
                process_events(&mut state, &mut engine, now)?;
            }
            enqueue_place(&mut state, &engine, order, Reply::Async(tx))?;
        }
        self.drive_now()?;
        Ok(rx)
    }

    fn submit_cancel(
        &self,
        pair: String,
        orders: Vec<OrderId>,
    ) -> Result<oneshot::Receiver<Result<CancelOrdersResult, TradingVenueError>>, TradingVenueError>
    {
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            let mut engine = self
                .engine
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            if !state.managed_replay {
                let now = local_now(&engine)?;
                process_events(&mut state, &mut engine, now)?;
            }
            enqueue_cancel(&mut state, &engine, pair, orders, Reply::Async(tx))?;
        }
        self.drive_now()?;
        Ok(rx)
    }
}

impl TradingVenue for PaperTradingVenue {
    fn mode(&self) -> &'static str {
        if self.simulation_config().is_some() {
            "simulation"
        } else {
            "paper"
        }
    }
    fn strategy_view(&self) -> Self {
        let mut view = self.clone();
        view.execution_access = false;
        view
    }

    fn simulation_config(&self) -> Option<crate::simulation::SimulationConfig> {
        Some(self.state.lock().unwrap().simulation)
    }
    fn simulation_time_model(&self) -> PaperTimeModel {
        self.engine.lock().unwrap().config.time_model
    }
    fn begin_simulation(&self) -> Result<(), TradingVenueError> {
        if !self.execution_access {
            return Err(TradingVenueError::Unavailable);
        }
        let mut s = self.state.lock().unwrap();
        let mut e = self.engine.lock().unwrap();
        s.simulation.validate().map_err(TradingVenueError::Paper)?;
        if !s.operations.is_empty() || !s.events.is_empty() {
            return Err(TradingVenueError::Unavailable);
        }
        if matches!(e.clock, PaperClock::Realtime) {
            e.clock = PaperClock::Replay { now_ms: 0 };
            e.time_floor = i64::MIN;
        }
        e.max_trade_delay_ms = None;
        e.simulation_active = true;
        s.simulation_active = true;
        s.managed_replay = true;
        record(&e, "simulation_model", || {
            serde_json::json!({"config":s.simulation,"time_model":e.config.time_model,
            "execution_model":"exchange_timeline_fifo_v2","ordering":"market,operations,settlement,query,responses,delivery"})
        });
        Ok(())
    }

    fn next_internal_time(&self) -> Option<i64> {
        if !self.execution_access {
            return None;
        }
        let s = self.state.lock().unwrap();
        let e = self.engine.lock().unwrap();
        let cancellation = if s.simulation_active && e.settlement_issues.is_empty() {
            e.cancel_at
                .values()
                .min()
                .and_then(|t| e.config.time_model.exchange_to_local_ms(*t).ok())
        } else {
            None
        };
        s.events
            .first_key_value()
            .map(|(k, _)| k.0)
            .into_iter()
            .chain(cancellation)
            .min()
    }
    fn current_time_ms(&self) -> Option<i64> {
        match self.engine.lock().unwrap().clock {
            PaperClock::Replay { now_ms } => Some(now_ms),
            _ => None,
        }
    }
    fn set_replay_waker(&self, waker: Option<Waker>) {
        if !self.execution_access {
            return;
        }
        self.state.lock().unwrap().waker = waker;
    }
    fn set_replay_driver(&self, active: bool) {
        if !self.execution_access {
            return;
        }
        self.state.lock().unwrap().managed_replay = active;
    }
    fn advance_replay_time(&self, time_ms: i64) -> Result<(), TradingVenueError> {
        if !self.execution_access {
            return Err(TradingVenueError::Unavailable);
        }
        self.engine
            .lock()
            .map_err(|_| TradingVenueError::StatePoisoned)?
            .advance_replay_time(time_ms)
            .map_err(TradingVenueError::Paper)
    }
    fn process_internal_events(&self, local_ms: i64) -> Result<(), TradingVenueError> {
        if !self.execution_access {
            return Err(TradingVenueError::Unavailable);
        }
        let mut s = self
            .state
            .lock()
            .map_err(|_| TradingVenueError::StatePoisoned)?;
        let mut e = self
            .engine
            .lock()
            .map_err(|_| TradingVenueError::StatePoisoned)?;
        process_events(&mut s, &mut e, local_ms)
    }
    fn recorder(&self) -> Option<crate::execution_recording::ExecutionRecorder> {
        self.engine.lock().unwrap().recorder.clone()
    }
    fn has_pending_operations(&self) -> bool {
        if !self.execution_access {
            return false;
        }
        let s = self.state.lock().unwrap();
        !s.operations.is_empty() || s.pending_notification_count() > 0
    }
    fn user_events_enabled(&self) -> bool {
        self.execution_access && self.state.lock().unwrap().user_events_enabled
    }
    fn enable_user_events(&self) {
        if self.execution_access {
            self.state.lock().unwrap().user_events_enabled = true;
        }
    }
    fn drain_user_events(&self) -> Vec<(i64, UserEvent)> {
        if !self.execution_access {
            return Vec::new();
        }
        self.state
            .lock()
            .unwrap()
            .ready_user_events
            .drain(..)
            .collect()
    }
    fn paper_settlement_status(&self) -> Option<PaperSettlementStatus> {
        if !self.execution_access {
            return None;
        }
        let s = self.state.lock().unwrap();
        let status = s.settlement_status(&self.engine.lock().unwrap());
        Some(status)
    }
    fn record_paper_settlement(&self) {
        if !self.execution_access {
            return;
        }
        let s = self.state.lock().unwrap();
        let engine = self.engine.lock().unwrap();
        let force = engine.recorder.as_ref().is_some_and(|r| {
            matches!(
                r.profile(),
                crate::execution_recording::RecordingProfile::Diagnostic {
                    queue: crate::execution_recording::QueueRecording::Full
                        | crate::execution_recording::QueueRecording::Periodic { .. }
                        | crate::execution_recording::QueueRecording::Delta { .. }
                }
            )
        });
        engine.record_queue(force);
        record(&engine, "paper_settlement", || {
            let mut data = engine.settlement_record_data();
            let pending = s.operations.len() + s.pending_notification_count();
            data["latency_model"] = serde_json::json!(s.latency);
            data["simulation"] = serde_json::json!(s.simulation_active.then_some(s.simulation));
            data["pending_operations"] = serde_json::json!(pending);
            data["pending_operation_details"] = serde_json::json!(
                s.operations
                    .values()
                    .map(PendingOperation::json)
                    .collect::<Vec<_>>()
            );
            data["unsettled"] = serde_json::json!(data["unsettled"] == true || pending > 0);
            data
        });
    }
    fn mark_market_incomplete(&self, reason: &str) {
        if !self.execution_access {
            return;
        }
        self.engine.lock().unwrap().mark_incomplete(reason);
    }
    fn balances(&self) -> TradingVenueFuture<'_, Vec<BalanceSnapshot>> {
        Box::pin(async move {
            let recorder = self.recorder();
            if recorder.is_none() {
                return self.query_balances().await;
            }
            crate::execution_recording::operation(
                recorder.as_ref(),
                "balances",
                serde_json::json!({}),
                self.query_balances(),
            )
            .await
        })
    }

    fn open_orders<'a>(&'a self, pair: &'a str) -> TradingVenueFuture<'a, Vec<OpenOrder>> {
        Box::pin(async move {
            let recorder = self.recorder();
            if recorder.is_none() {
                return self.query_orders(pair).await;
            }
            crate::execution_recording::operation(
                recorder.as_ref(),
                "open_orders",
                serde_json::json!({"pair":pair}),
                async move { self.query_orders(pair).await },
            )
            .await
        })
    }

    fn account_snapshot<'a>(&'a self, pair: &'a str) -> TradingVenueFuture<'a, AccountSnapshot> {
        Box::pin(async move {
            let recorder = self.recorder();
            if recorder.is_none() {
                return self.query_account(pair).await;
            }
            crate::execution_recording::operation(
                recorder.as_ref(),
                "account_snapshot",
                serde_json::json!({"pair":pair}),
                async move { self.query_account(pair).await },
            )
            .await
        })
    }
    fn place_order(&self, request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder> {
        Box::pin(async move {
            let recorder = self.recorder();
            if recorder.is_none() {
                return self
                    .submit_place(request.order)?
                    .await
                    .map_err(|_| TradingVenueError::Unavailable)?;
            }
            crate::execution_recording::operation(
                recorder.as_ref(),
                "place_order",
                serde_json::json!(&request),
                async move {
                    self.submit_place(request.order)?
                        .await
                        .map_err(|_| TradingVenueError::Unavailable)?
                },
            )
            .await
        })
    }
    fn cancel_orders<'a>(
        &'a self,
        pair: &'a str,
        orders: Vec<OrderId>,
    ) -> TradingVenueFuture<'a, CancelOrdersResult> {
        Box::pin(async move {
            let recorder = self.recorder();
            if recorder.is_none() {
                return self
                    .submit_cancel(pair.into(), orders)?
                    .await
                    .map_err(|_| TradingVenueError::Unavailable)?;
            }
            crate::execution_recording::operation(
                recorder.as_ref(),
                "cancel_orders",
                serde_json::json!({"pair":pair,"order_ids":orders}),
                async move {
                    self.submit_cancel(pair.into(), orders)?
                        .await
                        .map_err(|_| TradingVenueError::Unavailable)?
                },
            )
            .await
        })
    }
    fn on_market_event(&self, event: &MarketEvent) -> Result<(), TradingVenueError> {
        self.on_market_event_recovering(event)?;
        if !self.engine.lock().unwrap().settlement_issues.is_empty() {
            return Err(TradingVenueError::Paper(
                PaperExecutionError::InvalidTradeStream,
            ));
        }
        Ok(())
    }
    fn on_market_event_recovering(&self, event: &MarketEvent) -> Result<(), TradingVenueError> {
        self.apply_market(event, None)
    }
    fn on_simulation_market(
        &self,
        event: &MarketEvent,
        received_at_ms: i64,
    ) -> Result<(), TradingVenueError> {
        self.apply_market(event, Some(received_at_ms))
    }
}
impl PaperTradingVenue {
    fn apply_market(
        &self,
        event: &MarketEvent,
        received_at_ms: Option<i64>,
    ) -> Result<(), TradingVenueError> {
        if !self.execution_access {
            return Err(TradingVenueError::Unavailable);
        }
        {
            let mut s = self
                .state
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            let mut e = self
                .engine
                .lock()
                .map_err(|_| TradingVenueError::StatePoisoned)?;
            // 受信した約定を登録してから、自動確定の直前にだけ口座を取得する。
            let mut before = None;
            let (_, user_events) = e.apply_market_before_settlement_with_user_events(
                event,
                received_at_ms,
                s.user_events_enabled,
                !s.operations.is_empty() || s.pending_notification_count() > 0,
                |engine, boundary| {
                    before = engine
                        .has_due_settlement(boundary)
                        .then(|| snapshot(engine));
                },
            );
            if let MarketEvent::DepthUpdated { pair, depth } = event
                && pair == &e.config.pair
                && depth.is_complete()
            {
                s.observe_depth(depth.last_timestamp(), depth.is_diff());
            }
            let now = local_now(&e)?;
            if before.is_some_and(|before| snapshot(&e) != before) {
                s.publish_market(&e, now)?;
            }
            if !user_events.is_empty() {
                s.enqueue_user_events(&e, now, user_events, false)?;
            }
        }
        self.drive_now()
    }
}

fn process_events(
    s: &mut State,
    e: &mut PaperExecutionEngine,
    local_ms: i64,
) -> Result<(), TradingVenueError> {
    if let PaperClock::Replay { now_ms } = e.clock {
        if local_ms < now_ms {
            return Err(TradingVenueError::Paper(PaperExecutionError::InvalidClock));
        }
    }
    while s
        .events
        .first_key_value()
        .is_some_and(|(key, _)| key.0 <= local_ms)
    {
        let ((at, priority, _), scheduled) = s.events.pop_first().unwrap();
        let mut context = scheduled.context;
        let event = scheduled.event;
        if let PaperClock::Replay { now_ms } = e.clock {
            e.advance_replay_time(at.max(now_ms))
                .map_err(TradingVenueError::Paper)?;
        }
        let executed = local_now(e)?;
        if s.simulation_active && priority > 0 {
            settle_simulation(s, e, executed)?;
        }
        context.event_time_ms = Some(executed);
        // 内部イベントはその実行時刻を明示する。元要求の共有時計に上書きさせない。
        context.replay_clock = None;
        crate::execution_recording::sync_scope(context, || -> Result<(), TradingVenueError> {
            match event {
                Internal::Query(event) => query::process(s, e, event, executed)?,
                Internal::Place {
                    id,
                    order,
                    requested_without_book,
                    response_at,
                    response_delay,
                    entry_delay_ms,
                    stalled,
                    worker_collision,
                    worker_slot,
                    worker_predecessor: _,
                    worker_handover_ms: _,
                    reply,
                } => {
                    let placement = if requested_without_book {
                        Err(PaperExecutionError::ExecutionModelUnavailable(
                            PaperModelUnavailable::MissingBook,
                        ))
                    } else {
                        e.place_order_with_user_events(order, s.user_events_enabled)
                    };
                    let (result, user_events) = match placement.map_err(TradingVenueError::Paper) {
                        Ok((placed, events)) => (Ok(placed), events),
                        Err(err) => (Err(err), Vec::new()),
                    };
                    let accepted_id = result.as_ref().ok().and_then(|v| v.order_id);
                    if let Some(PendingOperation::Place { accepted, .. }) =
                        s.operations.get_mut(&id)
                    {
                        *accepted = Some(accepted_id);
                    }
                    let original_response_at = response_at;
                    let response_at = response_at.max(add(executed, response_delay)?);
                    if response_at > original_response_at
                        && let Some(slot) = worker_slot
                    {
                        extend_worker_completion(s, e, slot, id, response_at)?;
                    }
                    record(e, "paper_operation_effective", || {
                        serde_json::json!({"id":id,"local_ms":executed,"scheduled_local_ms":at,
                                    "exchange_ms":e.config.time_model.local_to_exchange_ms(executed).ok(),
                                    "order_id":accepted_id,"effective_exchange_ms":accepted_id.and_then(|id|e.effective_after.get(&id).copied()),"success":result.is_ok(),
                                    "entry_delay_ms":entry_delay_ms,"response_delay_ms":response_delay,
                                    "stalled":stalled,"worker_collision":worker_collision,"fast_empty":false})
                    });
                    if result.is_ok() {
                        s.publish(e, response_at, id)?;
                        s.enqueue_user_events(e, executed, user_events, true)?;
                    }
                    s.enqueue(
                        response_at,
                        Internal::PlaceResponse {
                            id,
                            result,
                            worker_slot,
                            reply,
                        },
                    )?;
                }
                Internal::CancelPrecheck {
                    id,
                    pair,
                    orders,
                    full_entry,
                    full_response_at,
                    response_delay,
                    full_entry_delay_ms,
                    fast_entry_delay_ms,
                    fast_response_delay,
                    worker_slot,
                    worker_predecessor,
                    worker_handover_ms,
                    worker_collision,
                    stalled,
                    reply,
                } => {
                    if pair == e.config.pair && !e.has_cancellable_orders(&pair, &orders) {
                        let fast_response_at = add(executed, fast_response_delay)?;
                        record(e, "paper_operation_effective", || {
                            serde_json::json!({"id":id,"local_ms":executed,"scheduled_local_ms":at,
                            "exchange_ms":e.config.time_model.local_to_exchange_ms(executed).ok(),
                            "success":true,"fast_empty":true,"worker_collision":false,
                            "stalled":false,"entry_delay_ms":fast_entry_delay_ms,
                            "response_delay_ms":fast_response_delay})
                        });
                        if let Some(PendingOperation::Cancel {
                            effective,
                            exchange,
                            response,
                            entry_delay_ms,
                            response_delay_ms,
                            stalled: pending_stalled,
                            worker_collision: pending_collision,
                            fast_empty,
                            ..
                        }) = s.operations.get_mut(&id)
                        {
                            *effective = executed;
                            *exchange = e.config.time_model.local_to_exchange_ms(executed).ok();
                            *response = fast_response_at;
                            *entry_delay_ms = fast_entry_delay_ms;
                            *response_delay_ms = fast_response_delay;
                            *pending_stalled = false;
                            *pending_collision = false;
                            *fast_empty = true;
                        }
                        if let Some(slot) = worker_slot {
                            if fast_response_at > full_response_at {
                                extend_worker_completion(s, e, slot, id, fast_response_at)?;
                            } else if fast_response_at < full_response_at
                                && let Some(pool) = &mut s.worker_pool
                            {
                                pool.shorten(slot, id, fast_response_at);
                            }
                        }
                        s.enqueue(
                            fast_response_at,
                            Internal::CancelResponse {
                                id,
                                result: Ok(CancelOrdersResult::default()),
                                worker_slot,
                                reply,
                            },
                        )?;
                    } else {
                        s.enqueue(
                            full_entry.max(executed),
                            Internal::Cancel {
                                id,
                                pair,
                                orders,
                                response_at: full_response_at,
                                response_delay,
                                fast_response_delay: Some(fast_response_delay),
                                worker_slot,
                                worker_predecessor,
                                worker_handover_ms,
                                entry_delay_ms: full_entry_delay_ms,
                                stalled,
                                worker_collision,
                                reply,
                            },
                        )?;
                    }
                }
                Internal::Cancel {
                    id,
                    pair,
                    orders,
                    response_at,
                    response_delay,
                    fast_response_delay,
                    worker_slot,
                    worker_predecessor: _,
                    worker_handover_ms: _,
                    entry_delay_ms,
                    stalled,
                    worker_collision,
                    reply,
                } => {
                    let result = if pair != e.config.pair {
                        Err(TradingVenueError::Paper(
                            PaperExecutionError::PairMismatch {
                                expected: e.config.pair.clone(),
                                actual: pair,
                            },
                        ))
                    } else {
                        Ok(e.cancel_orders(&pair, orders))
                    };
                    let fast_empty = fast_response_delay.is_some()
                        && matches!(&result, Ok(result) if result.orders.is_empty());
                    let effective_response_delay = if fast_empty {
                        fast_response_delay.unwrap()
                    } else {
                        response_delay
                    };
                    let original_response_at = response_at;
                    let response_at = if fast_empty {
                        add(executed, effective_response_delay)?
                    } else {
                        response_at.max(add(executed, effective_response_delay)?)
                    };
                    if fast_empty {
                        if let Some(PendingOperation::Cancel {
                            response,
                            response_delay_ms,
                            fast_empty: pending_fast_empty,
                            ..
                        }) = s.operations.get_mut(&id)
                        {
                            *response = response_at;
                            *response_delay_ms = effective_response_delay;
                            *pending_fast_empty = true;
                        }
                        if let Some(slot) = worker_slot {
                            if response_at > original_response_at {
                                extend_worker_completion(s, e, slot, id, response_at)?;
                            } else if response_at < original_response_at
                                && let Some(pool) = &mut s.worker_pool
                            {
                                pool.shorten(slot, id, response_at);
                            }
                        }
                    } else if response_at > original_response_at
                        && let Some(slot) = worker_slot
                    {
                        extend_worker_completion(s, e, slot, id, response_at)?;
                    }
                    record(e, "paper_operation_effective", || {
                        serde_json::json!({"id":id,"local_ms":executed,"scheduled_local_ms":at,
                        "exchange_ms":e.config.time_model.local_to_exchange_ms(executed).ok(),"success":result.is_ok(),
                        "entry_delay_ms":entry_delay_ms,"response_delay_ms":effective_response_delay,
                        "stalled":stalled,"worker_collision":worker_collision,"fast_empty":fast_empty})
                    });
                    if result.is_ok() && !fast_empty {
                        s.publish(e, response_at, id)?;
                    }
                    s.enqueue(
                        response_at,
                        Internal::CancelResponse {
                            id,
                            result,
                            worker_slot,
                            reply,
                        },
                    )?;
                }
                Internal::PlaceResponse {
                    id,
                    result,
                    worker_slot,
                    reply,
                } => {
                    if executed > at
                        && let Some(slot) = worker_slot
                    {
                        extend_worker_completion(s, e, slot, id, executed)?;
                    }
                    record(
                        e,
                        "paper_operation_response",
                        || serde_json::json!({"id":id,"local_ms":executed,"scheduled_local_ms":at,"success":result.is_ok()}),
                    );
                    s.operations.remove(&id);
                    if let Some(slot) = worker_slot
                        && let Some(pool) = &mut s.worker_pool
                    {
                        pool.complete(slot, id);
                    }
                    reply.send(result, s);
                }
                Internal::CancelResponse {
                    id,
                    result,
                    worker_slot,
                    reply,
                } => {
                    if executed > at
                        && let Some(slot) = worker_slot
                    {
                        extend_worker_completion(s, e, slot, id, executed)?;
                    }
                    record(e, "paper_operation_response", || {
                        serde_json::json!({"id":id,"local_ms":executed,"scheduled_local_ms":at,
                        "success":result.is_ok(),"meaning":"acceptance_ack","settlement_pending":!e.cancel_at.is_empty()})
                    });
                    s.operations.remove(&id);
                    if let Some(slot) = worker_slot
                        && let Some(pool) = &mut s.worker_pool
                    {
                        pool.complete(slot, id);
                    }
                    reply.send(result, s);
                }
                Internal::Publish { id, snapshot } => {
                    s.local = snapshot;
                    record(
                        e,
                        "paper_local_state",
                        || serde_json::json!({"operation_id":id,"local_ms":executed,"scheduled_local_ms":at,"account":s.local}),
                    );
                }
                Internal::UserNotify { events } => {
                    s.deliver_user_events(e, executed, events);
                }
            }
            Ok(())
        })?;
    }
    if s.simulation_active {
        settle_simulation(s, e, local_ms)?;
    }
    if matches!(e.clock, PaperClock::Replay { .. }) {
        e.advance_replay_time(local_ms)
            .map_err(TradingVenueError::Paper)?;
    }
    Ok(())
}

#[derive(Debug)]
enum Reply<T> {
    Async(oneshot::Sender<Result<T, TradingVenueError>>),
    Command(u64),
}
#[derive(Debug)]
enum Completion {
    Query(u64, Result<query::Part, TradingVenueError>),
    Place(u64, Result<PlacedOrder, TradingVenueError>),
    Cancel(u64, Result<CancelOrdersResult, TradingVenueError>),
}
trait Complete {
    fn completion(id: u64, result: Result<Self, TradingVenueError>) -> Completion
    where
        Self: Sized;
}
impl Complete for PlacedOrder {
    fn completion(id: u64, result: Result<Self, TradingVenueError>) -> Completion {
        Completion::Place(id, result)
    }
}
impl Complete for CancelOrdersResult {
    fn completion(id: u64, result: Result<Self, TradingVenueError>) -> Completion {
        Completion::Cancel(id, result)
    }
}
impl Complete for query::Part {
    fn completion(id: u64, result: Result<Self, TradingVenueError>) -> Completion {
        Completion::Query(id, result)
    }
}
impl<T: Complete> Reply<T> {
    fn send(self, result: Result<T, TradingVenueError>, state: &mut State) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(result);
            }
            Self::Command(id) => state.completed.push_back(T::completion(id, result)),
        }
    }
}
pub use owned::OwnedPaperExecution;

fn next_operation_id(s: &mut State) -> Result<u64, TradingVenueError> {
    let id = s
        .operation
        .checked_add(1)
        .ok_or(TradingVenueError::Paper(PaperExecutionError::InvalidClock))?;
    s.operation = id;
    Ok(id)
}

fn apply_entry_stall(
    s: &State,
    e: &PaperExecutionEngine,
    entry_local: i64,
) -> Result<(i64, bool), TradingVenueError> {
    let exchange = e
        .config
        .time_model
        .local_to_exchange_ms(entry_local)
        .map_err(TradingVenueError::Paper)?;
    let Some(window) = s.stall_window() else {
        return Ok((entry_local, false));
    };
    let (adjusted_exchange, stalled) = apply_minute_stall(exchange, window, s.latency.seed);
    if !stalled {
        return Ok((entry_local, false));
    }
    let adjusted_local = e
        .config
        .time_model
        .exchange_to_local_ms(adjusted_exchange)
        .map_err(TradingVenueError::Paper)?;
    Ok((adjusted_local, true))
}

fn update_pending_response(s: &mut State, op_id: u64, response_at: i64) {
    match s.operations.get_mut(&op_id) {
        Some(PendingOperation::Place { response, .. })
        | Some(PendingOperation::Cancel { response, .. }) => {
            *response = (*response).max(response_at);
        }
        _ => {}
    }
}

fn update_pending_execution(
    s: &mut State,
    op_id: u64,
    effective: i64,
    exchange: Option<i64>,
    response: i64,
    stalled: bool,
) {
    match s.operations.get_mut(&op_id) {
        Some(PendingOperation::Place {
            effective: pending_effective,
            exchange: pending_exchange,
            response: pending_response,
            stalled: pending_stalled,
            ..
        })
        | Some(PendingOperation::Cancel {
            effective: pending_effective,
            exchange: pending_exchange,
            response: pending_response,
            stalled: pending_stalled,
            ..
        }) => {
            *pending_effective = effective;
            *pending_exchange = exchange;
            *pending_response = response;
            *pending_stalled = stalled;
        }
        _ => {}
    }
}

fn worker_linkage(event: &Internal) -> Option<(Option<usize>, Option<u64>, Option<i64>)> {
    match event {
        Internal::Place {
            worker_slot,
            worker_predecessor,
            worker_handover_ms,
            ..
        }
        | Internal::Cancel {
            worker_slot,
            worker_predecessor,
            worker_handover_ms,
            ..
        }
        | Internal::CancelPrecheck {
            worker_slot,
            worker_predecessor,
            worker_handover_ms,
            ..
        } => Some((*worker_slot, *worker_predecessor, *worker_handover_ms)),
        _ => None,
    }
}

fn extend_worker_completion(
    s: &mut State,
    e: &PaperExecutionEngine,
    slot: usize,
    root_op_id: u64,
    new_response_at: i64,
) -> Result<(), TradingVenueError> {
    update_pending_response(s, root_op_id, new_response_at);
    if let Some(pool) = &mut s.worker_pool {
        pool.extend(slot, root_op_id, new_response_at);
    }
    let mut propagation = VecDeque::from([(root_op_id, new_response_at)]);
    while let Some((predecessor_id, predecessor_response_at)) = propagation.pop_front() {
        let matching: Vec<((i64, u8, u64), i64)> = s
            .events
            .iter()
            .filter_map(|(key, scheduled)| {
                let (worker_slot, worker_predecessor, worker_handover_ms) =
                    worker_linkage(&scheduled.event)?;
                if worker_slot == Some(slot) && worker_predecessor == Some(predecessor_id) {
                    worker_handover_ms.map(|handover_ms| (*key, handover_ms))
                } else {
                    None
                }
            })
            .collect();
        for (key, handover_ms) in matching {
            let Some(scheduled) = s.events.remove(&key) else {
                continue;
            };
            let ScheduledInternal { context, mut event } = scheduled;
            let earliest = add(predecessor_response_at, handover_ms)?;
            let mut next_key = key;
            match &mut event {
                Internal::Place {
                    id,
                    response_at,
                    response_delay,
                    stalled,
                    ..
                } => {
                    if earliest > key.0 {
                        let (new_entry, new_stalled) = apply_entry_stall(s, e, earliest)?;
                        let follower_id = *id;
                        let new_response = (*response_at).max(add(new_entry, *response_delay)?);
                        *response_at = new_response;
                        *stalled = *stalled || new_stalled;
                        let final_stalled = *stalled;
                        update_pending_execution(
                            s,
                            follower_id,
                            new_entry,
                            e.config.time_model.local_to_exchange_ms(new_entry).ok(),
                            new_response,
                            final_stalled,
                        );
                        if let Some(pool) = &mut s.worker_pool {
                            pool.extend(slot, follower_id, new_response);
                        }
                        propagation.push_back((follower_id, new_response));
                        next_key = (new_entry, key.1, key.2);
                    }
                }
                Internal::Cancel {
                    id,
                    response_at,
                    response_delay,
                    stalled,
                    ..
                } => {
                    if earliest > key.0 {
                        let (new_entry, new_stalled) = apply_entry_stall(s, e, earliest)?;
                        let follower_id = *id;
                        let new_response = (*response_at).max(add(new_entry, *response_delay)?);
                        *response_at = new_response;
                        *stalled = *stalled || new_stalled;
                        let final_stalled = *stalled;
                        update_pending_execution(
                            s,
                            follower_id,
                            new_entry,
                            e.config.time_model.local_to_exchange_ms(new_entry).ok(),
                            new_response,
                            final_stalled,
                        );
                        if let Some(pool) = &mut s.worker_pool {
                            pool.extend(slot, follower_id, new_response);
                        }
                        propagation.push_back((follower_id, new_response));
                        next_key = (new_entry, key.1, key.2);
                    }
                }
                Internal::CancelPrecheck {
                    id,
                    full_entry,
                    full_response_at,
                    response_delay,
                    stalled,
                    ..
                } => {
                    if earliest > *full_entry {
                        let (new_full_entry, new_stalled) = apply_entry_stall(s, e, earliest)?;
                        let follower_id = *id;
                        let new_full_response =
                            (*full_response_at).max(add(new_full_entry, *response_delay)?);
                        *full_entry = new_full_entry;
                        *full_response_at = new_full_response;
                        *stalled = *stalled || new_stalled;
                        let final_stalled = *stalled;
                        update_pending_execution(
                            s,
                            follower_id,
                            new_full_entry,
                            e.config
                                .time_model
                                .local_to_exchange_ms(new_full_entry)
                                .ok(),
                            new_full_response,
                            final_stalled,
                        );
                        if let Some(pool) = &mut s.worker_pool {
                            pool.extend(slot, follower_id, new_full_response);
                        }
                        propagation.push_back((follower_id, new_full_response));
                    }
                }
                _ => {}
            }
            s.events
                .insert(next_key, ScheduledInternal { context, event });
        }
    }
    Ok(())
}

fn enqueue_place(
    s: &mut State,
    e: &PaperExecutionEngine,
    order: DesiredLimitOrder,
    reply: Reply<PlacedOrder>,
) -> Result<(), TradingVenueError> {
    let now = local_now(e)?;
    let id = next_operation_id(s)?;
    let seed = s.latency.seed;
    let place_counter = next_counter(&mut s.place_seq)?;
    let mut rng = DeterministicRng::for_stream(seed, PLACE_STREAM_TAG, place_counter);
    let entry_delay = s.latency.placement.entry.sample(&mut rng);
    let response_delay = s.latency.placement.response.sample(&mut rng);
    let mut entry = add(now, entry_delay)?;
    let mut worker_slot = None;
    let mut worker_predecessor = None;
    let mut worker_handover_ms = None;
    let mut worker_collision = false;
    if s.worker_pool.is_some() {
        let worker_counter = next_counter(&mut s.worker_seq)?;
        let mut worker_rng = DeterministicRng::for_stream(seed, WORKER_STREAM_TAG, worker_counter);
        let pool = s.worker_pool.as_mut().expect("checked above");
        let acquired = pool
            .acquire(now, entry, &mut worker_rng)
            .map_err(TradingVenueError::Paper)?;
        worker_slot = Some(acquired.slot);
        worker_predecessor = acquired.predecessor_op_id;
        worker_handover_ms = acquired.handover_ms;
        worker_collision = acquired.worker_collision;
        entry = acquired.entry_ms;
    }
    let (entry, stalled) = apply_entry_stall(s, e, entry)?;
    let response = add(entry, response_delay)?;
    let info = PendingOperation::Place {
        id,
        requested: now,
        effective: entry,
        exchange: e.config.time_model.local_to_exchange_ms(entry).ok(),
        response,
        order: order.clone(),
        accepted: None,
        entry_delay_ms: entry_delay,
        response_delay_ms: response_delay,
        stalled,
        worker_collision,
    };
    record(e, "paper_operation_requested", || info.json());
    s.operations.insert(id, info);
    if let Err(error) = s.enqueue(
        entry,
        Internal::Place {
            id,
            order,
            // 復旧後に受付期限が来ても、板の無効中に出した注文は拒否する。
            requested_without_book: e.queue_model.invalid_book.is_some(),
            response_at: response,
            response_delay,
            entry_delay_ms: entry_delay,
            stalled,
            worker_collision,
            worker_slot,
            worker_predecessor,
            worker_handover_ms,
            reply,
        },
    ) {
        s.operations.remove(&id);
        return Err(error);
    }
    if let (Some(pool), Some(slot)) = (s.worker_pool.as_mut(), worker_slot) {
        pool.reserve(slot, id, response);
    }
    Ok(())
}
fn enqueue_cancel(
    s: &mut State,
    e: &PaperExecutionEngine,
    pair: String,
    orders: Vec<OrderId>,
    reply: Reply<CancelOrdersResult>,
) -> Result<(), TradingVenueError> {
    crate::bitbank_private::InvalidCancelOrderCount::validate(orders.len())
        .map_err(TradingVenueError::InvalidCancelOrderCount)?;
    let now = local_now(e)?;
    let id = next_operation_id(s)?;
    let seed = s.latency.seed;
    let cancel_counter = next_counter(&mut s.cancel_seq)?;
    let mut rng = DeterministicRng::for_stream(seed, CANCEL_STREAM_TAG, cancel_counter);
    let entry_delay = s.latency.cancellation.entry.sample(&mut rng);
    let response_delay = s.latency.cancellation.response.sample(&mut rng);
    let (fast_entry_delay, fast_response_delay) =
        if let Some(fast_empty) = &s.latency.cancellation.fast_empty {
            (
                Some(fast_empty.entry.sample(&mut rng)),
                Some(fast_empty.response.sample(&mut rng)),
            )
        } else {
            (None, None)
        };
    let mut entry = add(now, entry_delay)?;
    let mut worker_slot = None;
    let mut worker_predecessor = None;
    let mut worker_handover_ms = None;
    let mut worker_collision = false;
    if s.worker_pool.is_some() {
        let worker_counter = next_counter(&mut s.worker_seq)?;
        let mut worker_rng = DeterministicRng::for_stream(seed, WORKER_STREAM_TAG, worker_counter);
        let pool = s.worker_pool.as_mut().expect("checked above");
        let acquired = pool
            .acquire(now, entry, &mut worker_rng)
            .map_err(TradingVenueError::Paper)?;
        worker_slot = Some(acquired.slot);
        worker_predecessor = acquired.predecessor_op_id;
        worker_handover_ms = acquired.handover_ms;
        worker_collision = acquired.worker_collision;
        entry = acquired.entry_ms;
    }
    let (entry, stalled) = apply_entry_stall(s, e, entry)?;
    let response = add(entry, response_delay)?;
    let fast_delays = match (fast_entry_delay, fast_response_delay) {
        (Some(fast_entry_delay), Some(fast_response_delay)) => {
            Some((fast_entry_delay, fast_response_delay))
        }
        _ => None,
    };
    let precheck_at = match fast_delays {
        Some((fast_entry_delay, _)) => {
            let at = add(now, fast_entry_delay)?;
            (at < entry).then_some(at)
        }
        None => None,
    };
    let info = PendingOperation::Cancel {
        id,
        requested: now,
        effective: entry,
        exchange: e.config.time_model.local_to_exchange_ms(entry).ok(),
        response,
        orders: orders.clone(),
        entry_delay_ms: entry_delay,
        response_delay_ms: response_delay,
        stalled,
        worker_collision,
        fast_empty: false,
    };
    record(e, "paper_operation_requested", || info.json());
    s.operations.insert(id, info);
    if let Some(precheck_at) = precheck_at {
        let Some((fast_entry_delay, fast_response_delay)) = fast_delays else {
            unreachable!("precheck requires fast_empty delays");
        };
        if let Err(error) = s.enqueue(
            precheck_at,
            Internal::CancelPrecheck {
                id,
                pair,
                orders,
                full_entry: entry,
                full_response_at: response,
                response_delay,
                full_entry_delay_ms: entry_delay,
                fast_entry_delay_ms: fast_entry_delay,
                fast_response_delay,
                worker_slot,
                worker_predecessor,
                worker_handover_ms,
                worker_collision,
                stalled,
                reply,
            },
        ) {
            s.operations.remove(&id);
            return Err(error);
        }
    } else if let Err(error) = s.enqueue(
        entry,
        Internal::Cancel {
            id,
            pair,
            orders,
            response_at: response,
            response_delay,
            fast_response_delay,
            worker_slot,
            worker_predecessor,
            worker_handover_ms,
            entry_delay_ms: entry_delay,
            stalled,
            worker_collision,
            reply,
        },
    ) {
        s.operations.remove(&id);
        return Err(error);
    }
    if let (Some(pool), Some(slot)) = (s.worker_pool.as_mut(), worker_slot) {
        pool.reserve(slot, id, response);
    }
    Ok(())
}
fn enqueue_query(
    s: &mut State,
    e: &PaperExecutionEngine,
    pair: Option<&str>,
    endpoint: query::Endpoint,
    reply: impl FnOnce(u64) -> Reply<query::Part>,
) -> Result<u64, TradingVenueError> {
    let now = local_now(e)?;
    let id = next_operation_id(s)?;
    let seed = s.latency.seed;
    let (counter, tag) = match endpoint {
        Endpoint::Orders => (
            next_counter(&mut s.orders_query_seq)?,
            ORDERS_QUERY_STREAM_TAG,
        ),
        Endpoint::Balances => (
            next_counter(&mut s.balances_query_seq)?,
            BALANCES_QUERY_STREAM_TAG,
        ),
    };
    let mut rng = DeterministicRng::for_stream(seed, tag, counter);
    let latency = match endpoint {
        Endpoint::Orders => &s.latency.orders_query,
        Endpoint::Balances => &s.latency.balances_query,
    };
    let entry_delay = latency.entry.sample(&mut rng);
    let response_delay = latency.response.sample(&mut rng);
    let sample_at = add(now, entry_delay)?;
    let response_at = add(sample_at, response_delay)?;
    e.config
        .time_model
        .local_to_exchange_ms(sample_at)
        .map_err(TradingVenueError::Paper)?;
    let info = PendingOperation::Query {
        id,
        kind: endpoint.name(),
        pair: pair.map(str::to_owned),
        requested: now,
        sample: sample_at,
        response: response_at,
        sampled: None,
        entry_delay_ms: entry_delay,
        response_delay_ms: response_delay,
    };
    record(e, "paper_query_requested", || info.json());
    s.operations.insert(id, info);
    let enqueued = s.enqueue(
        sample_at,
        Internal::Query(QueryEvent::Sample {
            id,
            pair: pair.map(str::to_owned),
            endpoint,
            requested: now,
            response_delay,
            reply: reply(id),
        }),
    );
    if let Err(error) = enqueued {
        s.operations.remove(&id);
        return Err(error);
    }
    Ok(id)
}
