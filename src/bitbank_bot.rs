use crate::bitbank_structs::{
    BitbankCircuitBreakInfo, BitbankDepth, BitbankDepthDiff, BitbankDepthWhole,
    BitbankTickerResponse, BitbankTransactionDatum,
};
use crate::market_event::{
    MarketDepthSnapshot, MarketEvent, MarketEventConversionError, MarketTrade,
};
use crate::trading_venue::{NoTradingVenue, TradingVenue};
use crate::user_event::UserEvent;
use crate::websocket_handler::run_observed_websocket;
use crypto_botters::bitbank::BitbankOption;
use crypto_botters::websocket::WebSocketConfig;
use std::convert::Infallible;
use tokio::select;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;
use tracing::{Instrument, instrument::WithSubscriber};

/// ボットが受け取る市場データ、ユーザーイベント（Private Stream 相当）、またはユーザー定義のイベント。
/// 市場データはまずvenueに渡し（復旧経路では `on_market_event_recovering`）、その後で戦略に渡す。
/// paper tradingでは、この順序により戦略がwatermarkまで確定した注文・残高を参照できる。
#[derive(Debug, Clone, PartialEq)]
pub enum BotEvent<C = Infallible> {
    Market(MarketEvent),
    User(UserEvent),
    Custom(C),
}

/// 戦略が残高取得・発注・取消を行い、ボットへイベントを送るための窓口。
/// `venue()` でlive tradingまたはpaper tradingの注文・口座操作を利用できる。
/// クローンしても別口座は作らず、同じ口座と注文を操作する。
pub struct BotContext<C = Infallible, V = NoTradingVenue> {
    venue: V,
    account_state: crate::account_state::AccountStateHandle,
    received_at_ms: i64,
    time: Option<std::sync::Arc<std::sync::atomic::AtomicI64>>,
    pending: std::sync::Arc<std::sync::Mutex<Pending<C>>>,
}

// CにCloneを要求せず、同じ派生キューと注文・口座操作を共有する。
impl<C, V: Clone> Clone for BotContext<C, V> {
    fn clone(&self) -> Self {
        Self {
            venue: self.venue.clone(),
            account_state: self.account_state.clone(),
            received_at_ms: self.received_at_ms,
            time: self.time.clone(),
            pending: self.pending.clone(),
        }
    }
}

impl<C: Send + 'static, V: TradingVenue> BotContext<C, V> {
    /// このイベントが登録された時刻。API待機・配送滞留後も変わらない。
    pub fn received_at_ms(&self) -> i64 {
        self.received_at_ms
    }
    pub fn now_ms(&self) -> i64 {
        self.time
            .as_ref()
            .map(|t| t.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or_else(|| crate::execution_recording::timestamp_ms() as i64)
    }

    pub fn venue(&self) -> &V {
        &self.venue
    }

    /// Private Stream（`BotEvent::User`）を追従して更新されるローカル口座・注文状態キャッシュ。
    pub fn account_state(&self) -> &crate::account_state::AccountStateHandle {
        &self.account_state
    }

    /// ローカル仮想時刻にカスタムイベントを予約する。live経路・過去・閉じたcontextは拒否する。
    /// 同時刻は予約採番順。実行はreplayランナーが行う。模擬API待機中は時計が進む。
    pub fn schedule_at(&self, local_ms: i64, event: C) -> Result<(), ScheduleError> {
        self.time.as_ref().ok_or(ScheduleError::NotReplay)?;
        let now = self.now_ms();
        if local_ms < now {
            return Err(ScheduleError::Past);
        }
        let mut p = self.pending.lock().unwrap();
        if !p.open {
            return Err(ScheduleError::Closed);
        }
        if p.scheduled.len() >= p.schedule_limit {
            p.schedule_overflow = true;
            return Err(ScheduleError::Limit);
        }
        p.scheduled.push((local_ms, event));
        Ok(())
    }

    /// ローカル仮想時刻からの非負の遅延で予約する。加算の範囲外は拒否する。
    pub fn schedule_after(&self, delay_ms: i64, event: C) -> Result<(), ScheduleError> {
        self.time.as_ref().ok_or(ScheduleError::NotReplay)?;
        let now = self.now_ms();
        if delay_ms < 0 {
            return Err(ScheduleError::Past);
        }
        let at = now.checked_add(delay_ms).ok_or(ScheduleError::Overflow)?;
        self.schedule_at(at, event)
    }

    pub async fn emit(
        &self,
        event: BotEvent<C>,
    ) -> Result<(), mpsc::error::SendError<BotEvent<C>>> {
        {
            let pending = &self.pending;
            let mut guard = pending.lock().unwrap();
            if !guard.open {
                return Err(mpsc::error::SendError(event));
            }
            if guard.emitted >= guard.limit {
                guard.overflow = true;
                return Err(mpsc::error::SendError(event));
            }
            guard.emitted += 1;
            guard.queue.push_back(event);
            return Ok(());
        }
    }
}

/// 市場データなどを受け取り、発注や取消を判断する処理。
/// paper tradingの約定登録と、設定したwatermarkまでの残高更新は `handle_event()` の前に行う。
/// 戦略内でvenueへ市場データを再適用する必要はない。
/// ユーザー定義のイベントを使わない場合はCustomEventにInfallibleを指定する。
pub trait BotStrategy<V: TradingVenue = NoTradingVenue>: Send + 'static {
    type CustomEvent: Send + 'static;
    type Error: std::fmt::Debug + Send + 'static;

    /// Return a static, non-sensitive code for investigation. Error payloads are never formatted.
    fn error_code(_error: &Self::Error) -> &'static str {
        "strategy_error"
    }

    fn handle_event(
        &mut self,
        event: BotEvent<Self::CustomEvent>,
        ctx: &BotContext<Self::CustomEvent, V>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send;
}

#[derive(Clone)]
struct LiveUserEventObserver {
    account_state: crate::account_state::AccountStateHandle,
    auto_sync_enabled: bool,
    auto_sync_trigger: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: std::sync::Arc<tokio::sync::Notify>,
}

impl LiveUserEventObserver {
    fn apply(&self, user_event: &UserEvent, received_at_ms: i64) {
        self.account_state
            .apply_user_event(user_event, Some(received_at_ms));
        if self.auto_sync_enabled
            && matches!(
                user_event,
                UserEvent::StreamStatus(
                    crate::user_event::UserStreamStatus::Connected
                        | crate::user_event::UserStreamStatus::Reconnected { .. }
                        | crate::user_event::UserStreamStatus::EventDropped { .. }
                )
            )
        {
            self.auto_sync_trigger
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.wake.notify_one();
        }
    }
}

type LiveInput<C> = (i64, BotEvent<C>, tracing::Span);

struct PrivateEventSender<C> {
    tx: mpsc::UnboundedSender<LiveInput<C>>,
    observer: LiveUserEventObserver,
}

impl<C> PrivateEventSender<C> {
    fn send(&self, event: UserEvent) -> Result<(), ()> {
        self.send_at(crate::execution_recording::timestamp_ms() as i64, event)
    }

    fn send_at(&self, received_at_ms: i64, event: UserEvent) -> Result<(), ()> {
        if self.tx.is_closed() {
            return Err(());
        }
        self.observer.apply(&event, received_at_ms);
        self.tx
            .send((
                received_at_ms,
                BotEvent::User(event),
                tracing::Span::current(),
            ))
            .map_err(|_| ())
    }
}

/// 送信開始時のローカル時刻を保持する入力窓口。
/// 遅延Paperでは外部入力もこの時刻まで戦略へ公開しない。
pub struct BotEventSender<C> {
    tx: mpsc::Sender<LiveInput<C>>,
    user_observer: Option<LiveUserEventObserver>,
}
impl<C> Clone for BotEventSender<C> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            user_observer: self.user_observer.clone(),
        }
    }
}
impl<C> BotEventSender<C> {
    pub async fn send(
        &self,
        event: BotEvent<C>,
    ) -> Result<(), mpsc::error::SendError<BotEvent<C>>> {
        let received = crate::execution_recording::timestamp_ms() as i64;
        self.send_at(received, event).await
    }
    /// 外部フィードのコールバックで採取済みのローカル受信時刻を維持する。
    pub async fn send_at(
        &self,
        received_at_ms: i64,
        event: BotEvent<C>,
    ) -> Result<(), mpsc::error::SendError<BotEvent<C>>> {
        if !self.tx.is_closed()
            && let (Some(observer), BotEvent::User(user_event)) = (&self.user_observer, &event)
        {
            observer.apply(user_event, received_at_ms);
        }
        self.tx
            .send((received_at_ms, event, tracing::Span::current()))
            .await
            .map_err(|e| mpsc::error::SendError(e.0.1))
    }
}

/// ボットアクターを生かし続け、基本的なライフサイクル制御を提供するハンドル。
pub struct BotHandle<E> {
    event_tx: BotEventSender<E>,
    account_state: crate::account_state::AccountStateHandle,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<JoinHandle<Result<(), String>>>,
    span: tracing::Span,
}

impl<E: Send + 'static> BotHandle<E> {
    pub fn event_sender(&self) -> BotEventSender<E> {
        self.event_tx.clone()
    }

    /// アクターが更新しているローカル口座・注文状態キャッシュを返す。
    pub fn account_state(&self) -> &crate::account_state::AccountStateHandle {
        &self.account_state
    }

    pub async fn shutdown(mut self) -> Result<(), String> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        match self.join_handle.take() {
            Some(handle) => handle.await.map_err(|e| {
                tracing::error!(
                    parent: &self.span, event = "bot_join_failed",
                    canceled = e.is_cancelled(),
                    panicked = e.is_panic()
                );
                e.to_string()
            })?,
            _ => Ok(()),
        }
    }
}

impl<E> Drop for BotHandle<E> {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            tracing::info!(parent: &self.span, event = "bot_abort_requested", reason_code = "handle_dropped", action = "abort_task");
            handle.abort();
        }
    }
}

fn spawn_bot_actor<S, V>(
    strategy: S,
    venue: V,
    buffer: usize,
    account_state_config: crate::account_state::AccountStateConfig,
    auto_sync_pairs: Vec<String>,
    mut private_rx: mpsc::UnboundedReceiver<LiveInput<S::CustomEvent>>,
) -> BotHandle<S::CustomEvent>
where
    V: TradingVenue,
    S: BotStrategy<V>,
{
    let (tx, mut event_rx) = mpsc::channel(buffer);
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let run_id = crate::telemetry::next_id();
    let run_span = tracing::info_span!("bot", run_id);
    let handle_span = run_span.clone();
    let auto_sync_enabled = !auto_sync_pairs.is_empty();
    let mut runner = BotRunner::new(strategy, venue)
        .with_account_state_config(account_state_config)
        .with_auto_account_sync(auto_sync_pairs);
    let account_state = runner.account_state().clone();
    let event_tx = BotEventSender {
        tx,
        user_observer: Some(LiveUserEventObserver {
            account_state: account_state.clone(),
            auto_sync_enabled,
            auto_sync_trigger: runner.auto_sync_trigger.clone(),
            wake: runner.wake.clone(),
        }),
    };
    let join_handle = tokio::spawn(async move {
        let _lifetime = crate::telemetry::TaskLifetime("bot");
        tracing::info!(event = "bot_started", library_version = env!("CARGO_PKG_VERSION"));
        let mut stopping = false;
        let wake = runner.wake.clone();
        loop {
            if let Err(err) = runner.poll_live() {
                runner
                    .venue()
                    .mark_market_incomplete("bot processing failed");
                runner.record_settlement();
                tracing::error!(event = "bot_failed", stage = "processing", reason_code = err.reason_code(), action = "stop_bot");
                return Err(format!("bot processing failed: {err:?}"));
            }
            select! {
                biased;
                _ = &mut shutdown_rx, if !stopping => {
                    stopping = true;
                    event_rx.close();
                    private_rx.close();
                }
                maybe_event = async {
                    select! {
                        Some(event) = private_rx.recv() => Some(event),
                        Some(event) = event_rx.recv() => Some(event),
                        else => None,
                    }
                }, if !runner.handler_pending() || runner.venue().has_pending_operations() => {
                    let Some((received, event, source_span)) = maybe_event else {
                        // 将来の市場入力がなければwatermark待ちを完了できない。
                        // 送信済み操作はvenueに残し、shutdownを無期限に待たせない。
                        if runner.handler_pending() {
                            if runner.venue().has_pending_operations() {
                                runner.venue().mark_market_incomplete("shutdown with pending strategy operation");
                                runner.stop_pending_handler();
                            } else if let Err(err)=runner.drive_direct(false).await {
                                runner.venue().mark_market_incomplete("bot processing failed");
                                runner.record_settlement();
                                tracing::error!(event = "bot_failed", stage = "processing", reason_code = err.reason_code(), action = "stop_bot");
                return Err(format!("bot processing failed: {err:?}"));
                            }
                        }
                        break;
                    };
                    let source_span = if source_span.is_none() { tracing::Span::current() } else { source_span };
                    let delivery_span = tracing::info_span!(parent: &source_span, "bot_delivery", run_id);
                    let _source = delivery_span.enter();
                    tracing::debug!(event = "bot_input_received", received_at_ms = received,
                        processed_at_ms = crate::execution_recording::timestamp_ms());
                    if let Err(err) = runner.ingest_inner(None, event, true, None, false, false) {
                        runner.venue().mark_market_incomplete("bot input failed");
                        runner.record_settlement();
                        tracing::error!(event = "bot_failed", stage = "input", reason_code = err.reason_code(), action = "stop_bot");
                        return Err(format!("bot input failed: {err:?}"));
                    }
                }
                _ = wake.notified() => {}
            }
        }
        runner.record_settlement();
        tracing::info!(event = "bot_stopped", requested = stopping, reason_code = if stopping { "shutdown_requested" } else { "input_closed" }, pending_operations = runner.venue().has_pending_operations(), pending_deliveries = runner.pending_delivery_count());
        Ok(())
    }.instrument(run_span).with_current_subscriber());

    BotHandle {
        event_tx,
        account_state,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
        span: handle_span,
    }
}

/// BitbankのWebSocket接続から転送された生メッセージ。
#[derive(Debug, Clone)]
pub enum BitbankInboundMessage {
    Ticker(BitbankTickerResponse),
    Transactions(Vec<BitbankTransactionDatum>),
    DepthDiff(BitbankDepthDiff),
    DepthWhole(BitbankDepthWhole),
    /// WebSocket の配送欠落。次の完全板から復元をやり直す。
    DepthGap,
    CircuitBreakInfo(BitbankCircuitBreakInfo),
    /// 取引モード通知の配送欠落。次の通知で取引モードを確定する。
    MarketModeGap,
    /// 公開約定通知の配送欠落。取引履歴は完全板から復元できない。
    TradeGap,
}

impl BitbankInboundMessage {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Ticker(_) => "ticker",
            Self::Transactions(_) => "transactions",
            Self::DepthDiff(_) => "depth_diff",
            Self::DepthWhole(_) => "depth_whole",
            Self::DepthGap => "depth_gap",
            Self::MarketModeGap => "market_mode_gap",
            Self::TradeGap => "trade_gap",
            Self::CircuitBreakInfo(_) => "circuit_break_info",
        }
    }
    fn observation(&self) -> (Option<i64>, Option<String>) {
        match self {
            Self::Ticker(v) => (v.timestamp.as_i64(), None),
            Self::Transactions(v) => (v.last().map(|t| t.executed_at), None),
            Self::DepthDiff(v) => (Some(v.t), Some(crate::telemetry::safe(&v.s))),
            Self::DepthWhole(v) => (
                Some(v.timestamp),
                Some(crate::telemetry::safe(&v.sequenceId)),
            ),
            Self::CircuitBreakInfo(v) => (v.timestamp.as_i64(), None),
            Self::DepthGap | Self::MarketModeGap | Self::TradeGap => (None, None),
        }
    }
}

#[derive(Debug)]
pub struct BitbankMarketEventConverter {
    pair: String,
    depth: BitbankDepth,
    failures: crate::telemetry::Failures,
    depth_degraded: bool,
    waiting_logged: bool,
}

impl BitbankMarketEventConverter {
    pub fn new(pair: String) -> Self {
        let failures = crate::telemetry::Failures::new("market_conversion", &pair);
        Self {
            pair,
            depth: BitbankDepth::new(),
            failures,
            depth_degraded: false,
            waiting_logged: false,
        }
    }

    pub fn convert(
        &mut self,
        message: BitbankInboundMessage,
    ) -> Result<Option<MarketEvent>, MarketEventConversionError> {
        let kind = message.kind();
        let (event_time_ms, sequence_id) = message.observation();
        let was_complete = self.depth.is_complete();
        let previous_whole = self.depth.whole_sequence();
        let transaction_index = match &message {
            BitbankInboundMessage::Transactions(v) => {
                v.iter().position(|t| t.side != "buy" && t.side != "sell")
            }
            _ => None,
        };
        let transaction_id = match &message {
            BitbankInboundMessage::Transactions(v) => v
                .iter()
                .find(|t| t.side != "buy" && t.side != "sell")
                .map(|t| t.transaction_id),
            _ => None,
        };
        let result = self.convert_inner(message);
        match &result {
            Err(error) => {
                let (error_kind, reason_code, field, side, level_index) = match error {
                    MarketEventConversionError::InvalidDepth(e) => (
                        "invalid_depth",
                        e.reason_code,
                        e.field,
                        e.side,
                        e.level_index,
                    ),
                    MarketEventConversionError::InvalidTradeSide(_) => {
                        ("invalid_trade_side", "unknown_side", "side", None, None)
                    }
                };
                if self.failures.record_for(kind, reason_code) {
                    tracing::warn!(event = "market_conversion_failed", pair = %crate::telemetry::safe(&self.pair),
                        message_type = kind, error_kind, reason_code, field, side, level_index, transaction_index, transaction_id,
                        event_time_ms, sequence_id, action = "drop_message", failure_count = self.failures.total,
                        suppressed_count = self.failures.suppressed, book_complete = self.depth.is_complete(),
                        last_book_event_time_ms = self.depth.last_timestamp());
                }
                if error_kind == "invalid_depth" && !self.depth_degraded {
                    self.depth_degraded = true;
                    tracing::warn!(event = "market_feed_state", pair = %crate::telemetry::safe(&self.pair),
                        state = "degraded", reason_code, action = "retain_previous_book", book_complete = self.depth.is_complete());
                }
            }
            Ok(_) => {
                if let Some(failure_count) = self.failures.recover(kind) {
                    tracing::info!(event = "market_input_recovered", pair = %crate::telemetry::safe(&self.pair), message_type = kind,
                        failure_count, event_time_ms, sequence_id);
                }
                if kind == "depth_whole"
                    && self.depth.whole_sequence() != previous_whole
                    && self.depth.is_complete()
                    && (!was_complete || self.depth_degraded)
                {
                    self.depth_degraded = false;
                    tracing::info!(event = "market_feed_state", pair = %crate::telemetry::safe(&self.pair), state = "ready",
                        reason_code = "snapshot_applied", event_time_ms, sequence_id, book_complete = true);
                } else if kind == "depth_diff" && !self.depth.is_complete() && !self.waiting_logged
                {
                    self.waiting_logged = true;
                    // First wait is observable without logging every buffered diff.
                    tracing::info!(event = "market_snapshot_pending", pair = %crate::telemetry::safe(&self.pair), event_time_ms, sequence_id);
                }
            }
        }
        result
    }

    fn convert_inner(
        &mut self,
        message: BitbankInboundMessage,
    ) -> Result<Option<MarketEvent>, MarketEventConversionError> {
        let event = match message {
            BitbankInboundMessage::Ticker(ticker) => Some(MarketEvent::Ticker {
                pair: self.pair.clone(),
                ticker: ticker.into(),
            }),
            BitbankInboundMessage::Transactions(transactions) => {
                let transactions = transactions
                    .into_iter()
                    .map(MarketTrade::try_from)
                    .collect::<Result<Vec<_>, _>>()?;
                Some(MarketEvent::Transactions {
                    pair: self.pair.clone(),
                    transactions,
                })
            }
            BitbankInboundMessage::DepthGap => {
                self.depth = BitbankDepth::new();
                self.depth_degraded = true;
                self.waiting_logged = false;
                Some(MarketEvent::DepthUpdated {
                    pair: self.pair.clone(),
                    depth: MarketDepthSnapshot::empty(),
                })
            }
            BitbankInboundMessage::DepthDiff(depth_diff) => {
                self.depth
                    .insert_diff(depth_diff)
                    .map_err(MarketEventConversionError::InvalidDepth)?;
                if self.depth.is_complete() {
                    let mut depth = MarketDepthSnapshot::from(&self.depth);
                    depth.set_is_diff(true);
                    Some(MarketEvent::DepthUpdated {
                        pair: self.pair.clone(),
                        depth,
                    })
                } else {
                    None
                }
            }
            BitbankInboundMessage::DepthWhole(depth_whole) => {
                self.depth
                    .update_whole(depth_whole)
                    .map_err(MarketEventConversionError::InvalidDepth)?;
                if self.depth.is_complete() {
                    let mut depth = MarketDepthSnapshot::from(&self.depth);
                    depth.set_is_diff(false);
                    Some(MarketEvent::DepthUpdated {
                        pair: self.pair.clone(),
                        depth,
                    })
                } else {
                    None
                }
            }
            BitbankInboundMessage::TradeGap => Some(MarketEvent::TradeStreamIncomplete {
                pair: self.pair.clone(),
            }),
            BitbankInboundMessage::MarketModeGap => Some(MarketEvent::MarketModeUnavailable {
                pair: self.pair.clone(),
            }),
            BitbankInboundMessage::CircuitBreakInfo(info) => Some(MarketEvent::CircuitBreakInfo {
                pair: self.pair.clone(),
                info: info.into(),
            }),
        };

        Ok(event)
    }
}

async fn run_bitbank_pair_feed<E>(
    pair: String,
    client_options: Vec<BitbankOption>,
    websocket_config: WebSocketConfig,
    event_tx: BotEventSender<E>,
    observation: Option<crate::execution_recording::ExecutionRecorder>,
    stale_after: std::time::Duration,
) where
    E: Send + 'static,
{
    let (inbound_tx, mut inbound_rx) =
        mpsc::channel::<crate::websocket_handler::ObservedMessage>(128);
    let ws_task = tokio::spawn(
        run_observed_websocket(
            pair.clone(),
            client_options,
            websocket_config,
            inbound_tx,
            observation,
            stale_after,
        )
        .in_current_span()
        .with_current_subscriber(),
    );

    let mut converter = BitbankMarketEventConverter::new(pair.clone());
    let mut connection_epoch = 0;
    while let Some(observed) = inbound_rx.recv().await {
        if observed.connection_epoch != connection_epoch {
            converter.depth_degraded = true;
            connection_epoch = observed.connection_epoch;
        }
        let message = observed.message;
        let event = match observed.span.in_scope(|| converter.convert(message)) {
            Ok(event) => event,
            Err(_) => continue,
        };

        if let Some(event) = event {
            if event_tx
                .send_at(observed.received_at_ms, BotEvent::Market(event))
                .instrument(observed.span)
                .await
                .is_err()
            {
                tracing::debug!(event = "feed_stopped", pair = %crate::telemetry::safe(&pair), reason = "downstream_closed");
                break;
            }
        }
    }

    if ws_task.is_finished() {
        let reason_code = match ws_task.await {
            Ok(()) => "websocket_task_returned",
            Err(error) if error.is_panic() => "websocket_task_panicked",
            Err(_) => "websocket_task_cancelled",
        };
        tracing::error!(event = "feed_terminated", pair = %crate::telemetry::safe(&pair), reason_code, action = "stop_feed");
    } else {
        ws_task.abort();
    }
}

async fn run_bitbank_private_feed<E>(
    source: crate::bitbank_private_stream::PrivateStreamSource,
    event_tx: PrivateEventSender<E>,
) where
    E: Send + 'static,
{
    use crate::bitbank_private_stream::{
        BitbankPrivateStream, BitbankPrivateStreamError, PrivateStreamUpdate,
    };
    use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
    use std::time::Duration;

    const INITIAL_CONNECT_RETRY: Duration = Duration::from_secs(1);
    const MAX_CONNECT_RETRY: Duration = Duration::from_secs(30);

    let _lifetime = crate::telemetry::TaskLifetime("private_stream");
    let mut failures = crate::telemetry::Failures::new("private_stream", "private");
    let mut connect_delay = INITIAL_CONNECT_RETRY;
    let mut ever_connected = false;
    let mut disconnected_reason: Option<UserStreamResyncReason> = None;

    'connect: loop {
        let mut stream = match BitbankPrivateStream::connect_source(&source).await {
            Ok(stream) => {
                connect_delay = INITIAL_CONNECT_RETRY;
                let status = if let Some(reason) = disconnected_reason.take() {
                    tracing::info!(
                        event = "private_stream_state",
                        state = "reconnected",
                        reason_code = reason.as_str(),
                        action = "recommend_rest_resync"
                    );
                    UserStreamStatus::Reconnected { reason }
                } else if ever_connected {
                    tracing::info!(
                        event = "private_stream_state",
                        state = "reconnected",
                        reason_code = "transport_error",
                        action = "recommend_rest_resync"
                    );
                    UserStreamStatus::Reconnected {
                        reason: UserStreamResyncReason::TransportError,
                    }
                } else {
                    ever_connected = true;
                    tracing::info!(event = "private_stream_state", state = "connected");
                    UserStreamStatus::Connected
                };
                if event_tx.send(UserEvent::StreamStatus(status)).is_err() {
                    tracing::debug!(
                        event = "private_stream_stopped",
                        reason = "downstream_closed"
                    );
                    stream.close();
                    break 'connect;
                }
                stream
            }
            Err(error) if error.is_retryable_connect() => {
                let reason_code = error.reason_code();
                if failures.record_for("connect", reason_code) {
                    tracing::warn!(
                        event = "private_stream_connect_failed",
                        reason_code,
                        http_status = error.http_status(),
                        exchange_code = error.exchange_code(),
                        retry_delay_ms = connect_delay.as_millis() as u64,
                        failure_count = failures.total,
                        suppressed_count = failures.suppressed,
                        action = "retry_connect"
                    );
                }
                if disconnected_reason.is_none() {
                    disconnected_reason = Some(UserStreamResyncReason::TransportError);
                    if event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                            reason: UserStreamResyncReason::TransportError,
                        }))
                        .is_err()
                    {
                        tracing::debug!(
                            event = "private_stream_stopped",
                            reason = "downstream_closed"
                        );
                        break 'connect;
                    }
                }
                tokio::time::sleep(connect_delay).await;
                connect_delay = (connect_delay * 2).min(MAX_CONNECT_RETRY);
                continue 'connect;
            }
            Err(error) => {
                let reason = match error {
                    BitbankPrivateStreamError::ChannelAndToken { .. }
                    | BitbankPrivateStreamError::HttpStatus(401 | 403) => {
                        UserStreamResyncReason::AuthFailed
                    }
                    BitbankPrivateStreamError::InvalidResponse
                    | BitbankPrivateStreamError::InvalidEvent => {
                        UserStreamResyncReason::DecodeFailed
                    }
                    _ => UserStreamResyncReason::StreamClosed,
                };
                tracing::error!(
                    event = "private_stream_terminated",
                    reason_code = error.reason_code(),
                    http_status = error.http_status(),
                    exchange_code = error.exchange_code(),
                    action = "stop_private_stream"
                );
                let _ = event_tx.send(UserEvent::StreamStatus(UserStreamStatus::Terminated {
                    reason,
                }));
                break 'connect;
            }
        };

        if let Some(failure_count) = failures.recover("connect") {
            tracing::info!(
                event = "private_stream_recovered",
                stage = "connect",
                failure_count
            );
        }

        loop {
            let update = stream
                .next_update(async |reason| {
                    event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                            reason,
                        }))
                        .is_ok()
                })
                .await;
            match update {
                Ok(PrivateStreamUpdate::Recovered { reason }) => {
                    tracing::info!(
                        event = "private_stream_state",
                        state = "reconnected",
                        reason_code = reason.as_str(),
                        action = "recommend_rest_resync"
                    );
                    if event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                            reason,
                        }))
                        .is_err()
                    {
                        tracing::debug!(
                            event = "private_stream_stopped",
                            reason = "downstream_closed"
                        );
                        stream.close();
                        break 'connect;
                    }
                }
                Ok(PrivateStreamUpdate::Event(raw)) => {
                    let received = crate::execution_recording::timestamp_ms() as i64;
                    match UserEvent::try_from_bitbank_private(&raw) {
                        Ok(Some(user_event)) => {
                            if let Some(failure_count) = failures.recover("event") {
                                tracing::info!(
                                    event = "private_stream_recovered",
                                    stage = "event",
                                    failure_count
                                );
                            }
                            if event_tx.send_at(received, user_event).is_err() {
                                tracing::debug!(
                                    event = "private_stream_stopped",
                                    reason = "downstream_closed"
                                );
                                stream.close();
                                break 'connect;
                            }
                        }
                        Ok(None) => {
                            tracing::debug!(event = "private_stream_event_ignored");
                        }
                        Err(error) => {
                            let reason_code = error.reason_code();
                            if failures.record_for("event", reason_code) {
                                tracing::warn!(
                                    event = "private_stream_conversion_failed",
                                    reason_code,
                                    field = error.field(),
                                    action = "drop_event_recommend_resync",
                                    failure_count = failures.total,
                                    suppressed_count = failures.suppressed
                                );
                            }
                            if event_tx
                                .send_at(
                                    received,
                                    UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                                        reason: UserStreamResyncReason::ConversionFailed,
                                    }),
                                )
                                .is_err()
                            {
                                tracing::debug!(
                                    event = "private_stream_stopped",
                                    reason = "downstream_closed"
                                );
                                stream.close();
                                break 'connect;
                            }
                        }
                    }
                }
                Err(BitbankPrivateStreamError::InvalidEvent) => {
                    if failures.record_for("event", "invalid_event") {
                        tracing::warn!(
                            event = "private_stream_decode_failed",
                            reason_code = "invalid_event",
                            action = "drop_event_recommend_resync",
                            failure_count = failures.total,
                            suppressed_count = failures.suppressed
                        );
                    }
                    if event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                            reason: UserStreamResyncReason::DecodeFailed,
                        }))
                        .is_err()
                    {
                        tracing::debug!(
                            event = "private_stream_stopped",
                            reason = "downstream_closed"
                        );
                        stream.close();
                        break 'connect;
                    }
                }
                Err(BitbankPrivateStreamError::InvalidResponse) => {
                    if failures.record_for("subscribe", "invalid_response") {
                        tracing::warn!(
                            event = "private_stream_decode_failed",
                            reason_code = "invalid_response",
                            action = "reconnect_recommend_resync",
                            failure_count = failures.total,
                            suppressed_count = failures.suppressed
                        );
                    }
                    stream.close();
                    disconnected_reason = Some(UserStreamResyncReason::DecodeFailed);
                    if event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                            reason: UserStreamResyncReason::DecodeFailed,
                        }))
                        .is_err()
                    {
                        tracing::debug!(
                            event = "private_stream_stopped",
                            reason = "downstream_closed"
                        );
                        break 'connect;
                    }
                    tokio::time::sleep(connect_delay).await;
                    connect_delay = (connect_delay * 2).min(MAX_CONNECT_RETRY);
                    continue 'connect;
                }
                Err(error) if error.is_retryable_connect() => {
                    let reason_code = error.reason_code();
                    if failures.record_for("subscribe", reason_code) {
                        tracing::warn!(
                            event = "private_stream_retrying",
                            reason_code,
                            http_status = error.http_status(),
                            exchange_code = error.exchange_code(),
                            retry_delay_ms = connect_delay.as_millis() as u64,
                            failure_count = failures.total,
                            suppressed_count = failures.suppressed,
                            action = "reconnect"
                        );
                    }
                    stream.close();
                    disconnected_reason = Some(UserStreamResyncReason::TransportError);
                    if event_tx
                        .send(UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                            reason: UserStreamResyncReason::TransportError,
                        }))
                        .is_err()
                    {
                        tracing::debug!(
                            event = "private_stream_stopped",
                            reason = "downstream_closed"
                        );
                        break 'connect;
                    }
                    tokio::time::sleep(connect_delay).await;
                    connect_delay = (connect_delay * 2).min(MAX_CONNECT_RETRY);
                    continue 'connect;
                }
                Err(error) => {
                    let reason = match error {
                        BitbankPrivateStreamError::ChannelAndToken { .. }
                        | BitbankPrivateStreamError::HttpStatus(401 | 403) => {
                            UserStreamResyncReason::AuthFailed
                        }
                        BitbankPrivateStreamError::Transport
                        | BitbankPrivateStreamError::HttpStatus(_) => {
                            UserStreamResyncReason::TransportError
                        }
                        _ => UserStreamResyncReason::StreamClosed,
                    };
                    tracing::error!(
                        event = "private_stream_terminated",
                        reason_code = error.reason_code(),
                        http_status = error.http_status(),
                        exchange_code = error.exchange_code(),
                        action = "stop_private_stream"
                    );
                    stream.close();
                    let _ = event_tx.send(UserEvent::StreamStatus(UserStreamStatus::Terminated {
                        reason,
                    }));
                    break 'connect;
                }
            }
        }
    }
}

fn duplicate_bitbank_options(options: &[BitbankOption]) -> Vec<BitbankOption> {
    options
        .iter()
        .map(|option| match option {
            BitbankOption::Default => BitbankOption::Default,
            BitbankOption::Key(key) => BitbankOption::Key(key.clone()),
            BitbankOption::Secret(secret) => BitbankOption::Secret(secret.clone()),
            BitbankOption::HttpUrl(url) => BitbankOption::HttpUrl(*url),
            BitbankOption::HttpAuth(auth) => BitbankOption::HttpAuth(*auth),
            BitbankOption::RequestConfig(cfg) => BitbankOption::RequestConfig(cfg.clone()),
            BitbankOption::WebSocketUrl(url) => BitbankOption::WebSocketUrl(*url),
            BitbankOption::WebSocketChannels(channels) => {
                BitbankOption::WebSocketChannels(channels.clone())
            }
            BitbankOption::WebSocketConfig(config) => {
                BitbankOption::WebSocketConfig(config.clone())
            }
        })
        .collect()
}

/// BitbankのWebSocketフィードを[`BotStrategy`]に接続するビルダー。
pub struct BitbankBotBuilder<S, V = NoTradingVenue>
where
    V: TradingVenue,
    S: BotStrategy<V>,
{
    strategy: S,
    pairs: Vec<String>,
    default_options: Vec<BitbankOption>,
    websocket_config: WebSocketConfig,
    websocket_observation: Option<crate::execution_recording::ExecutionRecorder>,
    buffer_size: usize,
    stale_after: std::time::Duration,
    run_metadata: crate::telemetry::RunMetadata,
    user_events: bool,
    account_state_config: crate::account_state::AccountStateConfig,
    auto_account_sync: bool,
    auto_account_sync_pairs: Option<Vec<String>>,
    venue: V,
}

impl<S, V> BitbankBotBuilder<S, V>
where
    V: TradingVenue,
    S: BotStrategy<V>,
{
    pub fn new(strategy: S, venue: V) -> Self {
        Self {
            strategy,
            pairs: Vec::new(),
            default_options: Vec::new(),
            websocket_config: WebSocketConfig::default(),
            websocket_observation: None,
            buffer_size: 128,
            stale_after: std::time::Duration::from_secs(30),
            run_metadata: Default::default(),
            user_events: false,
            account_state_config: Default::default(),
            auto_account_sync: false,
            auto_account_sync_pairs: None,
            venue,
        }
    }

    /// Private Stream 相当のユーザーイベント（`BotEvent::User`）の配信を有効にする。
    ///
    /// live trading（[`crate::trading_venue::BitbankTradingVenue`]）では
    /// `BitbankPrivateStream` を購読して配送し、paper trading（[`crate::paper_execution::PaperTradingVenue`]）では
    /// 注文受付・約定・取消・残高変化を `PaperLatencyConfig::notification` に従って模擬配信する。
    pub fn with_user_events(mut self) -> Self {
        self.user_events = true;
        self
    }

    /// ローカル口座・注文状態キャッシュ（[`crate::account_state::AccountState`]）の保持上限を設定する。
    pub fn with_account_state_config(
        mut self,
        config: crate::account_state::AccountStateConfig,
    ) -> Self {
        self.account_state_config = config;
        self
    }

    /// 起動時および Private Stream の接続・再接続・イベント欠落時に、
    /// 購読ペアの `account_snapshot` を自動取得して [`crate::account_state::AccountState`] を同期する。
    /// [`Self::with_auto_account_sync_pairs`] で対象を明示した場合は、そちらを優先する。
    pub fn with_auto_account_sync(mut self) -> Self {
        self.auto_account_sync = true;
        self
    }

    /// 自動口座同期を有効にし、公開 WebSocket の購読とは独立して同期対象ペアを指定する。
    ///
    /// 指定したペアを起動時および Private Stream の接続・再接続・イベント欠落時に同期する。
    /// 空のリストを指定すると自動同期は行われない。
    pub fn with_auto_account_sync_pairs(mut self, pairs: Vec<String>) -> Self {
        self.auto_account_sync_pairs = Some(pairs);
        self
    }

    /// Non-sensitive application identity propagated to all runtime tasks.
    pub fn run_metadata(mut self, metadata: crate::telemetry::RunMetadata) -> Self {
        self.run_metadata = metadata;
        self
    }
    /// Diagnostic threshold for absence of valid WS input. Does not alter trading policy.
    pub fn feed_stale_after(mut self, duration: std::time::Duration) -> Self {
        self.stale_after = duration;
        self
    }

    pub fn add_pair(mut self, pair: impl Into<String>) -> Self {
        self.pairs.push(pair.into());
        self
    }

    pub fn with_pairs(mut self, pairs: Vec<String>) -> Self {
        self.pairs = pairs;
        self
    }

    pub fn websocket_config(mut self, websocket_config: WebSocketConfig) -> Self {
        self.websocket_config = websocket_config;
        self
    }

    /// WSコールバック冒頭の時計観測を指定したrecorderへ保存する。
    /// venueにも同じrecorderを渡すと、HTTPと同じrun_idに記録できる。
    pub fn websocket_observation(
        mut self,
        recorder: crate::execution_recording::ExecutionRecorder,
    ) -> Self {
        self.websocket_observation = Some(recorder);
        self
    }

    pub fn default_options(mut self, options: Vec<BitbankOption>) -> Self {
        self.default_options = options;
        self
    }

    pub fn buffer_size(mut self, size: usize) -> Self {
        self.buffer_size = size;
        self
    }

    pub fn spawn(self) -> BitbankBotRuntime<S::CustomEvent> {
        let application_span = self.run_metadata.span();
        let runtime_span = tracing::info_span!(parent: &application_span, "bot_runtime",
            runtime_id = crate::telemetry::next_id(), mode = self.venue.mode(),
            strategy_type = std::any::type_name::<S>(), venue_type = std::any::type_name::<V>());
        let _entered = runtime_span.enter();
        if self.user_events {
            self.venue.enable_user_events();
        }
        let user_events_enabled = self.venue.user_events_enabled();
        if self.pairs.is_empty() && !user_events_enabled {
            warn!(event = "bot_no_subscriptions");
        }

        tracing::info!(event = "bot_configured", library_version = env!("CARGO_PKG_VERSION"),
            subscriptions = ?self.pairs.iter().take(32).map(|p| crate::telemetry::safe(p)).collect::<Vec<_>>(),
            subscription_count = self.pairs.len(), subscriptions_truncated = self.pairs.len() > 32,
            user_events_enabled,
            buffer_capacity = self.buffer_size, feed_stale_after_ms = self.stale_after.as_millis() as u64);
        if self.buffer_size == 0 {
            tracing::error!(
                event = "configuration_invalid",
                field = "buffer_size",
                reason_code = "non_positive_capacity",
                action = "panic"
            );
        }
        let simulation = self.venue.simulation_config().is_some();
        let private_stream_source = if !simulation && user_events_enabled {
            self.venue.bitbank_private_stream_source()
        } else {
            None
        };
        if !simulation && self.user_events && private_stream_source.is_none() {
            warn!(
                event = "private_stream_unavailable",
                mode = self.venue.mode(),
                reason_code = "venue_does_not_support_private_stream"
            );
        }
        let (raw_tx, raw_rx) = mpsc::channel(self.buffer_size);
        let input_failed = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let auto_sync_pairs = match self.auto_account_sync_pairs {
            Some(pairs) => pairs,
            None if self.auto_account_sync => self.pairs.clone(),
            None => Vec::new(),
        };
        let (private_tx, private_rx) = mpsc::unbounded_channel();
        let actor = if simulation {
            spawn_simulation_actor(
                self.strategy,
                self.venue,
                self.buffer_size,
                raw_rx,
                input_failed.clone(),
                self.account_state_config,
                auto_sync_pairs,
            )
        } else {
            spawn_bot_actor(
                self.strategy,
                self.venue,
                self.buffer_size,
                self.account_state_config,
                auto_sync_pairs,
                private_rx,
            )
        };
        let event_tx = actor.event_sender();
        let mut feed_handles = Vec::new();

        let private_feed_handle = private_stream_source.map(|source| {
            let private_events = PrivateEventSender {
                tx: private_tx,
                observer: event_tx.user_observer.clone().expect("live event observer"),
            };
            tokio::spawn(
                run_bitbank_private_feed(source, private_events)
                    .in_current_span()
                    .with_current_subscriber(),
            )
        });

        for pair in self.pairs {
            let pair_options = duplicate_bitbank_options(&self.default_options);
            let tx = event_tx.clone();
            let config = self.websocket_config.clone();
            let observation = self.websocket_observation.clone();
            let raw_tx = raw_tx.clone();
            let failed = input_failed.clone();
            let stale_after = self.stale_after;
            let handle = tokio::spawn(
                async move {
                    if simulation {
                        crate::websocket_handler::run_simulation_websocket(
                            pair,
                            pair_options,
                            config,
                            raw_tx,
                            failed,
                            observation,
                            stale_after,
                        )
                        .await;
                    } else {
                        run_bitbank_pair_feed(
                            pair,
                            pair_options,
                            config,
                            tx,
                            observation,
                            stale_after,
                        )
                        .await;
                    }
                }
                .in_current_span()
                .with_current_subscriber(),
            );
            feed_handles.push(handle);
        }

        BitbankBotRuntime {
            bot_handle: Some(actor),
            private_feed_handle,
            feed_handles,
        }
    }
}

impl<S: BotStrategy> BitbankBotBuilder<S, NoTradingVenue> {
    /// 注文・口座取得を使わない市場データ閲覧用の起動設定。
    pub fn market_data(strategy: S) -> Self {
        Self::new(strategy, NoTradingVenue)
    }
}

/// アクターとフィードタスクを生かし続けるランタイム。ランタイムをドロップすると
/// フィードタスクが中止される。正常に停止する必要がある場合は[`Self::shutdown`]を呼び出す。
pub struct BitbankBotRuntime<E> {
    bot_handle: Option<BotHandle<E>>,
    private_feed_handle: Option<JoinHandle<()>>,
    feed_handles: Vec<JoinHandle<()>>,
}

impl<E: Send + 'static> BitbankBotRuntime<E> {
    pub fn event_sender(&self) -> BotEventSender<E> {
        self.bot_handle
            .as_ref()
            .expect("bitbank bot runtime missing actor handle")
            .event_sender()
    }

    /// ランタイムが更新しているローカル口座・注文状態キャッシュを返す。
    /// live trading の Private Stream は戦略ハンドラが待機中でもキャッシュを更新する。
    /// 戦略に未配送の Private Stream 通知は件数制限なしで保持する。
    /// 更新の待機には [`crate::account_state::AccountStateHandle::subscribe_revision`] を使う。
    pub fn account_state(&self) -> &crate::account_state::AccountStateHandle {
        self.bot_handle
            .as_ref()
            .expect("bitbank bot runtime missing actor handle")
            .account_state()
    }

    /// Private Stream タスクが終了したかを返す。購読を設定していない場合は `None`。
    /// 致命的エラーの理由は口座キャッシュの `stream_termination_reason()` から取得できる。
    pub fn is_private_stream_finished(&self) -> Option<bool> {
        self.private_feed_handle
            .as_ref()
            .map(JoinHandle::is_finished)
    }

    pub async fn shutdown(mut self) -> Result<(), String> {
        for handle in self.feed_handles.iter().chain(&self.private_feed_handle) {
            handle.abort();
        }
        match self.bot_handle.take() {
            Some(bot_handle) => bot_handle.shutdown().await,
            _ => Ok(()),
        }
    }
}

impl<E> Drop for BitbankBotRuntime<E> {
    fn drop(&mut self) {
        for handle in self.feed_handles.iter().chain(&self.private_feed_handle) {
            handle.abort();
        }
        if let Some(bot_handle) = self.bot_handle.take() {
            drop(bot_handle);
        }
    }
}

/// 呼び出し元が独自の[`BitbankInboundMessage`]値のストリーム（たとえば、ログ再生）を提供する
/// 高度なシナリオ向けのヘルパー。この関数は`inbound_rx`からのメッセージを消費し、
/// 準備完了イベントを`event_tx`に転送する。
pub async fn forward_bitbank_messages<E>(
    pair: String,
    inbound_rx: &mut mpsc::Receiver<BitbankInboundMessage>,
    event_tx: &BotEventSender<E>,
) where
    E: Send + 'static,
{
    let mut converter = BitbankMarketEventConverter::new(pair.clone());
    while let Some(message) = inbound_rx.recv().await {
        let event = match converter.convert(message) {
            Ok(event) => event,
            Err(_) => continue,
        };

        if let Some(event) = event {
            if event_tx.send(BotEvent::Market(event)).await.is_err() {
                tracing::debug!(event = "feed_stopped", pair = %crate::telemetry::safe(&pair), reason = "downstream_closed");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // 合成の時刻/資金fixture用。注文をspread内に置き、先行数量を0にする。
    fn seeded_engine(
        mut engine: crate::paper_execution::PaperExecutionEngine,
        exchange_ms: i64,
    ) -> crate::paper_execution::PaperExecutionEngine {
        engine.apply_market_event(&crate::market_event::MarketEvent::DepthUpdated {
            pair: "btc_jpy".into(),
            depth: crate::market_event::MarketDepthSnapshot::new(
                std::collections::BTreeMap::from([(1_000_000.into(), literal("1.0"))]),
                std::collections::BTreeMap::from([(1.into(), literal("1.0"))]),
                exchange_ms,
            ),
        });
        engine
    }

    use super::*;
    use crate::book_units::{Quantity, literal};
    use crate::depth::Depth;
    use crate::order_domain::OrderSide;
    use serde_json::Number;

    use crate::order_domain::OrderId;
    use crate::trading_venue::{
        AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct ProbeVenue {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl TradingVenue for ProbeVenue {
        fn account_snapshot<'a>(
            &'a self,
            _pair: &'a str,
        ) -> TradingVenueFuture<'a, AccountSnapshot> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("snapshot");
                Ok(AccountSnapshot {
                    query: None,
                    open_orders: vec![],
                    balances: vec![],
                })
            })
        }
        fn place_order(&self, request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder> {
            NoTradingVenue.place_order(request)
        }
        fn cancel_orders<'a>(
            &'a self,
            pair: &'a str,
            ids: Vec<OrderId>,
        ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
            NoTradingVenue.cancel_orders(pair, ids)
        }
        fn on_market_event(&self, event: &MarketEvent) -> Result<(), TradingVenueError> {
            self.calls.lock().unwrap().push("apply");
            if matches!(event, MarketEvent::Transactions { pair, .. } if pair == "fail") {
                return Err(TradingVenueError::StatePoisoned);
            }
            Ok(())
        }
    }

    struct ProbeStrategy {
        handled: mpsc::UnboundedSender<()>,
        gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    }

    impl BotStrategy<ProbeVenue> for ProbeStrategy {
        type CustomEvent = ();
        type Error = String;
        async fn handle_event(
            &mut self,
            event: BotEvent<()>,
            ctx: &BotContext<(), ProbeVenue>,
        ) -> Result<(), Self::Error> {
            if let Some((entered, release)) = self.gate.take() {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            ctx.venue().calls.lock().unwrap().push(match event {
                BotEvent::Market(_) => "market",
                BotEvent::User(_) => "user",
                BotEvent::Custom(()) => "custom",
            });
            ctx.venue().account_snapshot("btc_jpy").await.unwrap();
            self.handled.send(()).unwrap();
            Ok(())
        }
    }

    fn transaction_event(pair: &str) -> BotEvent<()> {
        BotEvent::Market(MarketEvent::Transactions {
            pair: pair.to_owned(),
            transactions: vec![],
        })
    }

    async fn wait_handled(receiver: &mut mpsc::UnboundedReceiver<()>) {
        tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn actor_applies_market_once_before_strategy() {
        let venue = ProbeVenue::default();
        let (handled, mut receiver) = mpsc::unbounded_channel();
        let runtime = BitbankBotBuilder::new(
            ProbeStrategy {
                handled,
                gate: None,
            },
            venue.clone(),
        )
        .spawn();
        let sender = runtime.event_sender();
        sender.send(transaction_event("btc_jpy")).await.unwrap();
        sender.send(BotEvent::Custom(())).await.unwrap();
        wait_handled(&mut receiver).await;
        wait_handled(&mut receiver).await;
        runtime.shutdown().await.unwrap();
        assert_eq!(
            *venue.calls.lock().unwrap(),
            ["apply", "market", "snapshot", "custom", "snapshot"]
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn next_market_event_cannot_apply_while_strategy_is_running() {
        let venue = ProbeVenue::default();
        let (handled, mut receiver) = mpsc::unbounded_channel();
        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let runtime = BitbankBotBuilder::new(
            ProbeStrategy {
                handled,
                gate: Some((entered, release_rx)),
            },
            venue.clone(),
        )
        .spawn();
        let sender = runtime.event_sender();
        sender.send(BotEvent::Custom(())).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        sender.send(transaction_event("btc_jpy")).await.unwrap();
        assert!(venue.calls.lock().unwrap().is_empty());
        release.send(()).unwrap();
        wait_handled(&mut receiver).await;
        wait_handled(&mut receiver).await;
        runtime.shutdown().await.unwrap();
        assert_eq!(
            *venue.calls.lock().unwrap(),
            ["custom", "snapshot", "apply", "market", "snapshot"]
        );
    }

    #[tokio::test]
    async fn market_data_runtime_delivers_events_without_credentials() {
        struct Strategy(Option<oneshot::Sender<()>>);
        impl BotStrategy for Strategy {
            type CustomEvent = Infallible;
            type Error = String;
            async fn handle_event(
                &mut self,
                event: BotEvent,
                ctx: &BotContext,
            ) -> Result<(), Self::Error> {
                assert!(matches!(event, BotEvent::Market(_)));
                assert!(matches!(
                    ctx.venue().account_snapshot("btc_jpy").await,
                    Err(TradingVenueError::Unavailable)
                ));
                self.0.take().unwrap().send(()).unwrap();
                Ok(())
            }
        }
        let (done, done_rx) = oneshot::channel();
        let runtime = BitbankBotBuilder::market_data(Strategy(Some(done))).spawn();
        runtime
            .event_sender()
            .send(BotEvent::Market(MarketEvent::Transactions {
                pair: "btc_jpy".into(),
                transactions: vec![],
            }))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), done_rx)
            .await
            .unwrap()
            .unwrap();
        runtime.shutdown().await.unwrap();
    }

    struct PaperProbe {
        snapshots: mpsc::UnboundedSender<AccountSnapshot>,
    }

    impl BotStrategy<crate::paper_execution::PaperTradingVenue> for PaperProbe {
        type CustomEvent = Infallible;
        type Error = String;
        async fn handle_event(
            &mut self,
            _event: BotEvent,
            ctx: &BotContext<Infallible, crate::paper_execution::PaperTradingVenue>,
        ) -> Result<(), Self::Error> {
            self.snapshots
                .send(ctx.venue().account_snapshot("btc_jpy").await.unwrap())
                .unwrap();
            Ok(())
        }
    }

    #[tokio::test]
    async fn manual_and_replayed_trades_update_paper_before_strategy_reads_account() {
        use crate::order_domain::{BalanceSnapshot, DesiredLimitOrder};
        use crate::paper_execution::{
            PaperExecutionConfig, PaperExecutionEngine, PaperTradingVenue,
        };
        let engine = PaperExecutionEngine::new(
            PaperExecutionConfig::bitbank_spot_default("btc_jpy").unwrap(),
            crate::paper_execution::PaperClock::Replay { now_ms: 0 },
            vec![
                BalanceSnapshot {
                    asset: "btc".into(),
                    free_amount: literal("0"),
                    locked_amount: literal("0"),
                    onhand_amount: literal("0"),
                },
                BalanceSnapshot {
                    asset: "jpy".into(),
                    free_amount: literal("1000"),
                    locked_amount: literal("0"),
                    onhand_amount: literal("1000"),
                },
            ],
            None,
        )
        .map(|engine| seeded_engine(engine, 0))
        .unwrap();
        let venue = PaperTradingVenue::new(engine)
            .with_simulation_config(crate::simulation::SimulationConfig { lookahead_ms: 200 })
            .unwrap();
        let occurred = crate::execution_recording::timestamp_ms() as i64 - 10;
        venue
            .place_order(
                DesiredLimitOrder::limit(
                    "btc_jpy".into(),
                    OrderSide::Buy,
                    literal("1"),
                    literal("100"),
                )
                .into(),
            )
            .await
            .unwrap();
        let (snapshots, mut receiver) = mpsc::unbounded_channel();
        let runtime = BitbankBotBuilder::new(PaperProbe { snapshots }, venue).spawn();
        let sender = runtime.event_sender();
        sender
            .send(BotEvent::Market(MarketEvent::Transactions {
                pair: "btc_jpy".into(),
                transactions: vec![MarketTrade {
                    amount: literal("0.25"),
                    executed_at: occurred,
                    price: literal("100"),
                    side: OrderSide::Sell,
                    transaction_id: 1,
                }],
            }))
            .await
            .unwrap();
        let (inbound, mut inbound_rx) = mpsc::channel(1);
        inbound
            .send(BitbankInboundMessage::Transactions(vec![
                BitbankTransactionDatum {
                    amount: literal("0.25"),
                    executed_at: occurred + 1,
                    price: literal("100"),
                    side: "sell".into(),
                    transaction_id: 2,
                },
            ]))
            .await
            .unwrap();
        drop(inbound);
        forward_bitbank_messages("btc_jpy".into(), &mut inbound_rx, &sender).await;
        for remaining in [literal("0.5"), literal("0.5")] {
            let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(snapshot.open_orders[0].remaining_amount, remaining);
            assert_eq!(
                snapshot
                    .balances
                    .iter()
                    .find(|b| b.asset == "btc")
                    .unwrap()
                    .free_amount,
                Quantity::ONE.checked_sub(remaining).unwrap().to_amount()
            );
        }
        runtime.shutdown().await.unwrap();
    }

    fn depth_whole() -> BitbankDepthWhole {
        serde_json::from_value(serde_json::json!({
            "asks": [["101", "1.5"]],
            "bids": [["100", "2.0"]],
            "asks_over": "0",
            "bids_under": "0",
            "asks_under": "0",
            "bids_over": "0",
            "ask_market": "0",
            "bid_market": "0",
            "timestamp": 1234,
            "sequenceId": "10"
        }))
        .unwrap()
    }

    #[test]
    fn bitbank_converter_waits_for_complete_depth() {
        let mut converter = BitbankMarketEventConverter::new("btc_jpy".to_owned());
        let diff = BitbankDepthDiff {
            a: vec![vec!["101".to_owned(), "0.5".to_owned()]],
            b: vec![vec!["100".to_owned(), "1.0".to_owned()]],
            ao: None,
            bu: None,
            au: None,
            bo: None,
            am: None,
            bm: None,
            t: 1200,
            s: "9".to_owned(),
        };

        let event = converter
            .convert(BitbankInboundMessage::DepthDiff(diff))
            .unwrap();
        assert!(event.is_none());

        let event = converter
            .convert(BitbankInboundMessage::DepthWhole(depth_whole()))
            .unwrap();

        let Some(MarketEvent::DepthUpdated { pair, depth }) = event else {
            panic!("expected depth update");
        };
        assert_eq!(pair, "btc_jpy");
        assert!(depth.is_complete());
        assert_eq!(depth.best_ask().unwrap().0, &literal("101"));
        assert_eq!(depth.best_bid().unwrap().0, &literal("100"));
        assert_eq!(depth.last_timestamp(), 1234);
    }

    #[test]
    fn bitbank_converter_preserves_wide_prices_in_snapshots_and_buffered_diffs() {
        use crate::telemetry::tests::Capture;
        let capture = Capture::default();
        let _guard = tracing::subscriber::set_default(capture.subscriber());
        let mut converter = BitbankMarketEventConverter::new("trx_jpy".to_owned());
        let high = "111111111111.0000";
        let diff = |sequence: &str, amount: &str| {
            serde_json::from_value::<BitbankDepthDiff>(serde_json::json!({
                "a": [["101", amount], [high, amount]],
                "b": [["100", amount]],
                "t": 1235, "s": sequence
            }))
            .unwrap()
        };
        assert!(
            converter
                .convert(BitbankInboundMessage::DepthDiff(diff("11", "0.5")))
                .unwrap()
                .is_none()
        );
        let whole = serde_json::from_value::<BitbankDepthWhole>(serde_json::json!({
            "asks": [["101", "1.5"], [high, "0.2103"]],
            "bids": [["100", "2"]],
            "asks_over": "0", "bids_under": "0", "asks_under": "0", "bids_over": "0",
            "ask_market": "0", "bid_market": "0", "timestamp": 1234, "sequenceId": "10"
        }))
        .unwrap();
        let Some(MarketEvent::DepthUpdated { depth, .. }) = converter
            .convert(BitbankInboundMessage::DepthWhole(whole))
            .unwrap()
        else {
            panic!("expected complete depth including wide prices");
        };
        assert!(depth.is_complete());
        assert_eq!(depth.asks().len(), 2);
        assert_eq!(depth.bids().len(), 1);
        assert_eq!(depth.asks()[&literal("101")], literal("0.5"));
        assert_eq!(depth.asks()[&literal(high)], literal("0.5"));
        assert_eq!(depth.best_ask().unwrap().0, &literal("101"));
        assert_eq!(depth.bids()[&literal("100")], literal("0.5"));
        assert_eq!(depth.last_timestamp(), 1235);
        let Some(MarketEvent::DepthUpdated { depth, .. }) = converter
            .convert(BitbankInboundMessage::DepthDiff(diff("12", "0")))
            .unwrap()
        else {
            panic!("expected depth update for deletion");
        };
        assert!(depth.is_complete());
        assert!(depth.asks().is_empty());
        assert!(depth.bids().is_empty());
        let events = capture.events();
        assert!(
            !events
                .iter()
                .any(|e| e["fields"]["event"] == "market_conversion_failed")
        );
    }

    #[test]
    fn bitbank_converter_maps_transactions_to_domain_side() {
        let mut converter = BitbankMarketEventConverter::new("btc_jpy".to_owned());
        let trade = BitbankTransactionDatum {
            amount: literal("2.5"),
            executed_at: 1000,
            price: literal("100"),
            side: "buy".to_owned(),
            transaction_id: 42,
        };

        let event = converter
            .convert(BitbankInboundMessage::Transactions(vec![trade]))
            .unwrap();

        let Some(MarketEvent::Transactions { pair, transactions }) = event else {
            panic!("expected transactions");
        };
        assert_eq!(pair, "btc_jpy");
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].side, OrderSide::Buy);
    }

    #[test]
    fn bitbank_converter_preserves_notification_transaction_order() {
        let mut converter = BitbankMarketEventConverter::new("btc_jpy".to_owned());
        let newest = BitbankTransactionDatum {
            amount: literal("1"),
            executed_at: 3000,
            price: literal("90"),
            side: "sell".to_owned(),
            transaction_id: 3,
        };
        let middle = BitbankTransactionDatum {
            amount: literal("1"),
            executed_at: 2000,
            price: literal("100"),
            side: "sell".to_owned(),
            transaction_id: 2,
        };
        let oldest = BitbankTransactionDatum {
            amount: literal("1"),
            executed_at: 1000,
            price: literal("110"),
            side: "sell".to_owned(),
            transaction_id: 1,
        };

        let event = converter
            .convert(BitbankInboundMessage::Transactions(vec![
                newest, middle, oldest,
            ]))
            .unwrap();

        let Some(MarketEvent::Transactions { transactions, .. }) = event else {
            panic!("expected transactions");
        };
        let ids = transactions
            .iter()
            .map(|trade| trade.transaction_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![3, 2, 1]);
    }

    #[test]
    fn bitbank_converter_rejects_unknown_transaction_side() {
        let mut converter = BitbankMarketEventConverter::new("btc_jpy".to_owned());
        let trade = BitbankTransactionDatum {
            amount: literal("2.5"),
            executed_at: 1000,
            price: literal("100"),
            side: "unknown".to_owned(),
            transaction_id: 42,
        };

        let err = converter
            .convert(BitbankInboundMessage::Transactions(vec![trade]))
            .unwrap_err();

        assert!(matches!(
            err,
            MarketEventConversionError::InvalidTradeSide(_)
        ));
    }

    #[tokio::test]
    async fn forward_bitbank_messages_emits_market_events() {
        let (inbound_tx, mut inbound_rx) = mpsc::channel(4);
        let (tx, mut event_rx) = mpsc::channel::<(i64, BotEvent, tracing::Span)>(4);
        let event_tx = BotEventSender {
            tx,
            user_observer: None,
        };

        inbound_tx
            .send(BitbankInboundMessage::Ticker(BitbankTickerResponse {
                sell: Some("101".to_owned()),
                buy: Some("100".to_owned()),
                high: "110".to_owned(),
                low: "90".to_owned(),
                open: "95".to_owned(),
                last: "100".to_owned(),
                vol: "12.5".to_owned(),
                timestamp: Number::from(1234),
            }))
            .await
            .unwrap();
        drop(inbound_tx);

        forward_bitbank_messages("btc_jpy".to_owned(), &mut inbound_rx, &event_tx).await;

        let (_, event, _) = event_rx.recv().await.unwrap();
        let BotEvent::Market(MarketEvent::Ticker { pair, ticker }) = event else {
            panic!("expected ticker");
        };
        assert_eq!(pair, "btc_jpy");
        assert_eq!(ticker.last, "100");
    }

    #[tokio::test]
    async fn live_private_stream_delivers_user_events_reconnects_and_drops_without_leaking_secrets()
    {
        use crate::bitbank_private::http_tests::serve;
        use crate::telemetry::tests::Capture;
        use crate::trading_venue::BitbankTradingVenue;
        use crate::user_event::{OrderStatus, UserStreamResyncReason, UserStreamStatus};
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            time::Duration,
        };

        struct UserCollector {
            events: mpsc::UnboundedSender<UserEvent>,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl BotStrategy<BitbankTradingVenue> for UserCollector {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                ctx: &BotContext<Self::CustomEvent, BitbankTradingVenue>,
            ) -> Result<(), Self::Error> {
                // 戦略用の view からは Private Stream を再有効化・直接参照できない。
                assert!(!ctx.venue().user_events_enabled());
                assert!(ctx.venue().bitbank_private_stream_source().is_none());
                match event {
                    BotEvent::Custom(()) => {
                        self.entered.notify_one();
                        self.release.notified().await;
                    }
                    BotEvent::User(event) => {
                        self.events.send(event).unwrap();
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let auth_first = r#"{"success":1,"data":{"pubnub_channel":"secret-channel-a","pubnub_token":"secret-token-1"}}"#;
        let auth_second = r#"{"success":1,"data":{"pubnub_channel":"secret-channel-b","pubnub_token":"secret-token-2"}}"#;
        let (private_api, auth_server) = serve([
            ("GET /v1/user/subscribe HTTP/1.1", None, auth_first),
            ("GET /v1/user/subscribe HTTP/1.1", None, auth_second),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (allow_batch, before_batch) = std::sync::mpsc::channel();
        let (allow_auth_error, before_auth_error) = std::sync::mpsc::channel();
        let (allow_recovery, before_recovery) = std::sync::mpsc::channel();
        let pubnub_server = std::thread::spawn(move || {
            let empty = r#"{"t":{"t":"100","r":1},"m":[]}"#;
            let first_batch = r#"{
                "t":{"t":"101","r":1},
                "m":[
                    {"d":{"method":"unknown_secret_method","params":{"secret":"secret-payload-1"}}},
                    {"d":{"method":"spot_order_new","params":[{"order_id":7,"pair":"btc_jpy","side":"buy","type":"limit","start_amount":"0.1","remaining_amount":"0.1","executed_amount":"0","price":"5000000","average_price":"0","post_only":true,"user_cancelable":true,"status":"UNFILLED","ordered_at":1710000000000}]}},
                    {"d":{"method":"spot_order","params":[{"order_id":7,"pair":"btc_jpy","side":"buy","type":"limit","start_amount":"0.1","remaining_amount":"0.1","executed_amount":"0","price":"5000000","average_price":"0","user_cancelable":true,"status":"SECRET_BAD_STATUS","ordered_at":1710000000000}]}},
                    {"d":{"method":"margin_payable_update","params":[{"amount":"100"}]}}
                ]
            }"#;
            let second_batch = r#"{
                "t":{"t":"200","r":2},
                "m":[
                    {"d":{"method":"asset_update","params":[{"asset":"jpy","amountPrecision":0,"freeAmount":"500000","lockedAmount":"500000","onhandAmount":"1000000","withdrawingAmount":"0"}]}}
                ]
            }"#;
            let responses = [
                (200, empty),
                (200, first_batch),
                (403, ""),
                (200, empty),
                (200, second_batch),
            ];
            for (index, (status, body)) in responses.into_iter().enumerate() {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(socket);
                for line in reader.by_ref().lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                match index {
                    1 => before_batch.recv_timeout(Duration::from_secs(5)).unwrap(),
                    2 => before_auth_error
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap(),
                    3 => before_recovery
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap(),
                    _ => {}
                }
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            // 後続のロングポーリングはクライアント停止まで保持して接続エラーを起こさない。
            if let Ok((socket, _)) = listener.accept() {
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(socket);
                let _ = reader.read_line(&mut String::new());
                std::thread::sleep(Duration::from_millis(200));
            }
        });

        let capture = Capture::default();
        let _guard = tracing::subscriber::set_default(capture.subscriber());
        let venue = BitbankTradingVenue::new(private_api).with_private_stream_endpoint(endpoint);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let runtime = BitbankBotBuilder::new(
            UserCollector {
                events: tx,
                entered: entered.clone(),
                release: release.clone(),
            },
            venue,
        )
        .buffer_size(1)
        .with_user_events()
        .spawn();

        let mut received = vec![
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        ];
        let state = runtime.account_state();
        let sender = runtime.event_sender();
        sender.send(BotEvent::Custom(())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        sender
            .send(BotEvent::Market(MarketEvent::Transactions {
                pair: "btc_jpy".into(),
                transactions: Vec::new(),
            }))
            .await
            .unwrap();
        assert_eq!(sender.tx.capacity(), 0);

        let mut revisions = state.subscribe_revision();
        allow_batch.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                revisions.changed().await.unwrap();
                if state.open_order(OrderId(7)).is_some() {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
        release.notify_one();

        tokio::time::timeout(Duration::from_secs(10), async {
            while received.len() < 4 {
                received.push(rx.recv().await.unwrap());
            }
        })
        .await
        .unwrap();

        let snapshot = crate::trading_venue::AccountSnapshot {
            open_orders: Vec::new(),
            balances: Vec::new(),
            query: None,
        };
        state.apply_snapshot("btc_jpy", &snapshot, None);
        assert_eq!(
            state.synced_account_snapshot("btc_jpy"),
            (true, Some(snapshot.clone()))
        );
        allow_auth_error.send(()).unwrap();

        let disconnected = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            disconnected,
            UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                reason: UserStreamResyncReason::AuthFailed,
            })
        );
        assert_eq!(state.synced_account_snapshot("btc_jpy"), (false, None));
        state.apply_snapshot("btc_jpy", &snapshot, None);
        assert_eq!(state.synced_account_snapshot("btc_jpy"), (false, None));
        allow_recovery.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while received.len() < 6 {
                received.push(rx.recv().await.unwrap());
            }
        })
        .await
        .unwrap();
        assert_eq!(state.synced_account_snapshot("btc_jpy"), (true, None));
        state.apply_snapshot("btc_jpy", &snapshot, None);
        assert_eq!(
            state.synced_account_snapshot("btc_jpy"),
            (true, Some(snapshot))
        );

        runtime.shutdown().await.unwrap();
        auth_server.join().unwrap();
        pubnub_server.join().unwrap();

        assert_eq!(
            received[0],
            UserEvent::StreamStatus(UserStreamStatus::Connected)
        );
        assert_eq!(
            received[1],
            UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                reason: UserStreamResyncReason::DecodeFailed
            })
        );
        assert!(matches!(
            &received[2],
            UserEvent::OrderNew(orders) if orders[0].order_id == OrderId(7) && orders[0].status == OrderStatus::Unfilled
        ));
        assert_eq!(
            received[3],
            UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                reason: UserStreamResyncReason::ConversionFailed
            })
        );
        assert_eq!(
            received[4],
            UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                reason: UserStreamResyncReason::ChannelChanged
            })
        );
        assert!(matches!(
            &received[5],
            UserEvent::BalanceUpdated(balances) if balances[0].asset == "jpy" && balances[0].free_amount == literal("500000")
        ));

        let logs = capture.text();
        for secret in [
            "secret-channel-a",
            "secret-channel-b",
            "secret-token-1",
            "secret-token-2",
            "secret-payload-1",
            "SECRET_BAD_STATUS",
        ] {
            assert!(!logs.contains(secret), "secret leaked into logs: {secret}");
        }
    }

    #[tokio::test]
    async fn live_private_stream_reports_auth_failure_and_stops_cleanly() {
        use crate::bitbank_private::http_tests::serve;
        use crate::telemetry::tests::Capture;
        use crate::trading_venue::BitbankTradingVenue;
        use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
        use std::time::Duration;

        struct UserCollector(mpsc::UnboundedSender<UserEvent>);
        impl BotStrategy<BitbankTradingVenue> for UserCollector {
            type CustomEvent = Infallible;
            type Error = String;
            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                _ctx: &BotContext<Self::CustomEvent, BitbankTradingVenue>,
            ) -> Result<(), Self::Error> {
                if let BotEvent::User(user_event) = event {
                    let _ = self.0.send(user_event);
                }
                Ok(())
            }
        }

        let (private_api, auth_server) = serve([(
            "GET /v1/user/subscribe HTTP/1.1",
            None,
            r#"{"success":0,"data":{"code":20001}}"#,
        )]);
        let capture = Capture::default();
        let _guard = tracing::subscriber::set_default(capture.subscriber());
        let venue = BitbankTradingVenue::new(private_api).with_private_stream();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runtime = BitbankBotBuilder::new(UserCollector(tx), venue).spawn();

        let status = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status,
            UserEvent::StreamStatus(UserStreamStatus::Terminated {
                reason: UserStreamResyncReason::AuthFailed
            })
        );
        assert_eq!(
            runtime.account_state().stream_termination_reason(),
            Some(UserStreamResyncReason::AuthFailed)
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.is_private_stream_finished() == Some(false) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(runtime.is_private_stream_finished(), Some(true));
        runtime.shutdown().await.unwrap();
        auth_server.join().unwrap();

        let events = capture.events();
        assert!(events.iter().any(|e| {
            e["fields"]["event"] == "private_stream_terminated"
                && e["fields"]["reason_code"] == "channel_and_token_failed"
                && e["fields"]["exchange_code"] == 20001
        }));
    }

    #[tokio::test]
    async fn live_private_stream_retries_transient_token_refresh_failure_and_recovers() {
        use crate::bitbank_private::http_tests::serve;
        use crate::telemetry::tests::Capture;
        use crate::trading_venue::BitbankTradingVenue;
        use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            time::Duration,
        };

        struct UserCollector(mpsc::UnboundedSender<UserEvent>);
        impl BotStrategy<BitbankTradingVenue> for UserCollector {
            type CustomEvent = Infallible;
            type Error = String;
            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                _ctx: &BotContext<Self::CustomEvent, BitbankTradingVenue>,
            ) -> Result<(), Self::Error> {
                if let BotEvent::User(user_event) = event {
                    let _ = self.0.send(user_event);
                }
                Ok(())
            }
        }

        let auth_first =
            r#"{"success":1,"data":{"pubnub_channel":"channel-a","pubnub_token":"token-1"}}"#;
        // トークン再取得の1回目は一時障害（exchange_code: None）を返す。
        let auth_transient_failure =
            r#"{"success":1,"data":{"pubnub_channel":"","pubnub_token":""}}"#;
        let auth_recovered =
            r#"{"success":1,"data":{"pubnub_channel":"channel-a","pubnub_token":"token-2"}}"#;
        let auth_still_rejected = r#"{"success":1,"data":{"pubnub_channel":"channel-a","pubnub_token":"rejected-token"}}"#;
        let (private_api, auth_server) = serve([
            ("GET /v1/user/subscribe HTTP/1.1", None, auth_first),
            (
                "GET /v1/user/subscribe HTTP/1.1",
                None,
                auth_transient_failure,
            ),
            ("GET /v1/user/subscribe HTTP/1.1", None, auth_still_rejected),
            ("GET /v1/user/subscribe HTTP/1.1", None, auth_recovered),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let pubnub_server = std::thread::spawn(move || {
            let empty = r#"{"t":{"t":"100","r":1},"m":[]}"#;
            let recovered_batch = r#"{
                "t":{"t":"101","r":1},
                "m":[
                    {"d":{"method":"asset_update","params":[{"asset":"btc","amountPrecision":8,"freeAmount":"1.5","lockedAmount":"0","onhandAmount":"1.5","withdrawingAmount":"0"}]}}
                ]
            }"#;
            let expected = [
                ("token-1", "0", None, 200, empty),
                ("token-1", "100", Some("1"), 503, ""),
                ("token-1", "100", Some("1"), 403, ""),
                // 同一チャンネルで復旧するためカーソル（tt=100, tr=1）を維持したまま再購読する。
                ("rejected-token", "100", Some("1"), 401, ""),
                ("token-2", "100", Some("1"), 200, recovered_batch),
            ];
            for (expected_auth, expected_tt, expected_tr, status, body) in expected {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(socket);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let path = req_line.split_whitespace().nth(1).unwrap();
                let url = reqwest::Url::parse(&format!("http://example.test{path}")).unwrap();
                let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(query["auth"], expected_auth);
                assert_eq!(query["tt"], expected_tt);
                assert_eq!(query.get("tr").map(|v| v.as_ref()), expected_tr);
                for line in reader.by_ref().lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            if let Ok((socket, _)) = listener.accept() {
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(socket);
                let _ = reader.read_line(&mut String::new());
                std::thread::sleep(Duration::from_millis(200));
            }
        });

        let capture = Capture::default();
        let _guard = tracing::subscriber::set_default(capture.subscriber());
        let venue = BitbankTradingVenue::new(private_api).with_private_stream_endpoint(endpoint);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runtime = BitbankBotBuilder::new(UserCollector(tx), venue)
            .with_user_events()
            .spawn();

        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while received.len() < 4 {
                received.push(rx.recv().await.unwrap());
            }
        })
        .await
        .unwrap();

        runtime.shutdown().await.unwrap();
        auth_server.join().unwrap();
        pubnub_server.join().unwrap();

        assert_eq!(
            received[0],
            UserEvent::StreamStatus(UserStreamStatus::Connected)
        );
        assert_eq!(
            received[1],
            UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                reason: UserStreamResyncReason::TransportError
            })
        );
        assert_eq!(
            received[2],
            UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                reason: UserStreamResyncReason::TransportError
            })
        );
        assert!(matches!(
            &received[3],
            UserEvent::BalanceUpdated(balances) if balances[0].asset == "btc" && balances[0].free_amount == literal("1.5")
        ));
        let events = capture.events();
        assert!(events.iter().any(|e| {
            e["fields"]["event"] == "private_stream_retrying"
                && e["fields"]["action"] == "retry_token_refresh"
        }));
        assert!(
            !events
                .iter()
                .any(|e| e["fields"]["event"] == "private_stream_terminated")
        );
    }

    #[tokio::test]
    async fn bot_runner_tracks_paper_user_events_and_matches_diagnostics() {
        use crate::account_state::AccountSyncState;
        use crate::order_domain::{BalanceSnapshot, DesiredLimitOrder};
        use crate::paper_execution::{
            PaperClock, PaperExecutionConfig, PaperExecutionEngine, PaperTradingVenue,
        };
        use crate::user_event::OrderStatus;

        let engine = PaperExecutionEngine::new(
            PaperExecutionConfig::bitbank_spot_default("btc_jpy").unwrap(),
            PaperClock::Replay { now_ms: 0 },
            vec![
                BalanceSnapshot {
                    asset: "btc".into(),
                    free_amount: literal("0"),
                    locked_amount: literal("0"),
                    onhand_amount: literal("0"),
                },
                BalanceSnapshot {
                    asset: "jpy".into(),
                    free_amount: literal("1000"),
                    locked_amount: literal("0"),
                    onhand_amount: literal("1000"),
                },
            ],
            None,
        )
        .map(|engine| seeded_engine(engine, 0))
        .unwrap();

        let (venue, diagnostics) = PaperTradingVenue::with_diagnostics(engine);
        let venue = venue.with_user_events();

        struct PlaceAndObserve {
            placed: bool,
            observed_open_on_order_new: bool,
        }

        impl BotStrategy<PaperTradingVenue> for PlaceAndObserve {
            type CustomEvent = ();
            type Error = String;

            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                ctx: &BotContext<Self::CustomEvent, PaperTradingVenue>,
            ) -> Result<(), Self::Error> {
                match event {
                    BotEvent::Custom(()) if !self.placed => {
                        self.placed = true;
                        ctx.venue()
                            .place_order(
                                DesiredLimitOrder::limit(
                                    "btc_jpy".into(),
                                    OrderSide::Buy,
                                    literal("1"),
                                    literal("100"),
                                )
                                .into(),
                            )
                            .await
                            .map_err(|e| format!("{e:?}"))?;
                    }
                    BotEvent::User(UserEvent::OrderNew(orders)) => {
                        let id = orders[0].order_id;
                        if ctx.account_state().open_order(id).is_some() {
                            self.observed_open_on_order_new = true;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut runner = BotRunner::new(
            PlaceAndObserve {
                placed: false,
                observed_open_on_order_new: false,
            },
            venue,
        )
        .with_auto_account_sync(vec!["btc_jpy".into()]);

        // Trigger initial auto-sync and place an order
        runner
            .process(10, None, BotEvent::Custom(()))
            .await
            .unwrap();
        assert_eq!(
            runner.account_state().sync_state(),
            AccountSyncState::Synced
        );
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
        assert_eq!(runner.account_state().open_orders("btc_jpy").len(), 1);
        assert!(runner.strategy.as_ref().unwrap().observed_open_on_order_new);

        // Execute full fill via market trade + watermark progression
        runner
            .process(
                20,
                None,
                BotEvent::Market(MarketEvent::Transactions {
                    pair: "btc_jpy".into(),
                    transactions: vec![MarketTrade {
                        amount: literal("1"),
                        executed_at: 20,
                        price: literal("100"),
                        side: OrderSide::Sell,
                        transaction_id: 1,
                    }],
                }),
            )
            .await
            .unwrap();
        runner.venue().advance_trade_watermark(20).unwrap();
        runner.poll_replay().await.unwrap();

        let diag = diagnostics.snapshot();
        let cached = runner.account_state().snapshot();
        assert!(cached.open_orders_for_pair("btc_jpy").is_empty());
        assert_eq!(cached.open_orders_for_pair("btc_jpy"), diag.open_orders());
        assert_eq!(cached.balances(), diag.balances());
        assert_eq!(cached.recent_trades().len(), 1);
        assert_eq!(cached.recent_closed_orders().len(), 1);
        assert_eq!(
            cached.recent_closed_orders()[0].status,
            OrderStatus::FullyFilled
        );
    }

    #[tokio::test]
    async fn builder_syncs_explicit_pairs_without_public_subscriptions() {
        use crate::order_domain::BalanceSnapshot;
        use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
        use std::time::Duration;

        #[derive(Clone)]
        struct SyncVenue(
            mpsc::UnboundedSender<(String, oneshot::Sender<crate::book_units::Amount>)>,
        );

        impl TradingVenue for SyncVenue {
            fn account_snapshot<'a>(
                &'a self,
                pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                Box::pin(async move {
                    let (complete, wait) = oneshot::channel();
                    self.0.send((pair.to_owned(), complete)).unwrap();
                    let amount = wait.await.unwrap();
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: amount,
                            locked_amount: literal("0"),
                            onhand_amount: amount,
                        }],
                        query: None,
                    })
                })
            }

            fn place_order(
                &self,
                request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                NoTradingVenue.place_order(request)
            }

            fn cancel_orders<'a>(
                &'a self,
                pair: &'a str,
                order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                NoTradingVenue.cancel_orders(pair, order_ids)
            }
        }

        struct Noop;
        impl BotStrategy<SyncVenue> for Noop {
            type CustomEvent = ();
            type Error = String;

            async fn handle_event(
                &mut self,
                _: BotEvent<()>,
                _: &BotContext<(), SyncVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let (requested, mut requests) = mpsc::unbounded_channel();
        let runtime = BitbankBotBuilder::new(Noop, SyncVenue(requested))
            .with_auto_account_sync_pairs(vec!["btc_jpy".into()])
            .spawn();
        assert!(runtime.feed_handles.is_empty());
        let sender = runtime.event_sender();
        let account_state = runtime.account_state();
        let reason = UserStreamResyncReason::TransportError;

        tokio::time::timeout(Duration::from_secs(2), async {
            // 起動直後の初期同期
            let (pair, complete) = requests.recv().await.unwrap();
            assert_eq!(pair, "btc_jpy");
            complete.send(literal("1")).unwrap();
            while account_state.balance("jpy").map(|b| b.free_amount) != Some(literal("1")) {
                tokio::task::yield_now().await;
            }
            assert!(account_state.is_pair_synced("btc_jpy"));

            // 同期済みペアへの Connected 通知では追加のスナップショットを取得しない。
            sender
                .send(BotEvent::User(UserEvent::StreamStatus(
                    UserStreamStatus::Connected,
                )))
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(100), requests.recv())
                    .await
                    .is_err()
            );

            // 切断で同期状態を失効させ、再接続時に再同期する。
            sender
                .send(BotEvent::User(UserEvent::StreamStatus(
                    UserStreamStatus::Disconnected { reason },
                )))
                .await
                .unwrap();
            assert!(!account_state.is_pair_synced("btc_jpy"));
            sender
                .send(BotEvent::User(UserEvent::StreamStatus(
                    UserStreamStatus::Reconnected { reason },
                )))
                .await
                .unwrap();
            let (pair, complete) = requests.recv().await.unwrap();
            assert_eq!(pair, "btc_jpy");
            assert!(!account_state.is_pair_synced(&pair));
            complete.send(literal("2")).unwrap();
            while account_state.balance("jpy").map(|b| b.free_amount) != Some(literal("2")) {
                tokio::task::yield_now().await;
            }
            assert!(account_state.is_pair_synced(&pair));
        })
        .await
        .unwrap();
        runtime.shutdown().await.unwrap();
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn bot_runner_auto_resyncs_on_stream_status_and_handles_sync_failure() {
        use crate::account_state::AccountSyncState;
        use crate::order_domain::{BalanceSnapshot, OpenOrder, OrderId, OrderType};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::{
            OrderStatus, UserOrderUpdate, UserStreamResyncReason, UserStreamStatus,
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct MockSyncVenue {
            calls: Arc<AtomicUsize>,
            responses: Arc<Mutex<Vec<Result<AccountSnapshot, ()>>>>,
        }

        impl TradingVenue for MockSyncVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let next = self.responses.lock().unwrap().remove(0);
                Box::pin(async move { next.map_err(|()| TradingVenueError::Unavailable) })
            }

            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }

            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct ObserveStrategy {
            saw_order_in_handler: bool,
        }

        impl BotStrategy<MockSyncVenue> for ObserveStrategy {
            type CustomEvent = ();
            type Error = String;

            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                ctx: &BotContext<Self::CustomEvent, MockSyncVenue>,
            ) -> Result<(), Self::Error> {
                if let BotEvent::User(UserEvent::OrderNew(orders)) = event
                    && ctx.account_state().open_order(orders[0].order_id).is_some()
                {
                    self.saw_order_in_handler = true;
                }
                Ok(())
            }
        }

        let snap_initial = AccountSnapshot {
            open_orders: vec![],
            balances: vec![BalanceSnapshot {
                asset: "jpy".into(),
                free_amount: literal("1000"),
                locked_amount: literal("0"),
                onhand_amount: literal("1000"),
            }],
            query: None,
        };
        let snap_resynced = AccountSnapshot {
            open_orders: vec![OpenOrder {
                order_id: OrderId(42),
                pair: "btc_jpy".into(),
                side: OrderSide::Buy,
                order_type: OrderType::Limit,
                remaining_amount: literal("0.5"),
                price: Some(literal("5000000")),
                post_only: Some(true),
            }],
            balances: vec![BalanceSnapshot {
                asset: "jpy".into(),
                free_amount: literal("500"),
                locked_amount: literal("500"),
                onhand_amount: literal("1000"),
            }],
            query: None,
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let venue = MockSyncVenue {
            calls: calls.clone(),
            responses: Arc::new(Mutex::new(vec![
                Ok(snap_initial),
                Ok(snap_resynced),
                Err(()),
                Err(()),
                Err(()),
                Err(()),
            ])),
        };

        let mut runner = BotRunner::new(
            ObserveStrategy {
                saw_order_in_handler: false,
            },
            venue,
        )
        .with_auto_account_sync(vec!["btc_jpy".into()]);

        // 1. Initial sync on first event
        runner
            .process(10, None, BotEvent::Custom(()))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(runner.account_state().is_pair_synced("btc_jpy"));

        // 2. OrderNew updates AccountState before strategy handle runs
        let order_update = UserOrderUpdate {
            order_id: OrderId(7),
            pair: "btc_jpy".into(),
            side: OrderSide::Buy,
            order_type: OrderType::Limit,
            status: OrderStatus::Unfilled,
            start_amount: Some(literal("0.1")),
            remaining_amount: Some(literal("0.1")),
            executed_amount: literal("0"),
            price: Some(literal("5000000")),
            average_price: literal("0"),
            trigger_price: None,
            post_only: Some(true),
            user_cancelable: true,
            ordered_at: 20,
            executed_at: None,
            canceled_at: None,
            expire_at: None,
            triggered_at: None,
        };
        runner
            .process(
                20,
                None,
                BotEvent::User(UserEvent::OrderNew(vec![order_update])),
            )
            .await
            .unwrap();
        assert!(runner.strategy.as_ref().unwrap().saw_order_in_handler);
        assert!(runner.account_state().open_order(OrderId(7)).is_some());

        // 3. Reconnected triggers automatic resync and replaces stale state
        runner
            .process(
                30,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                    reason: UserStreamResyncReason::TransportError,
                })),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
        assert!(runner.account_state().open_order(OrderId(7)).is_none());
        assert!(runner.account_state().open_order(OrderId(42)).is_some());

        // 4. EventDropped triggers resync. replayでは実時間待機なしの有限回再試行後に
        //    未同期状態を維持して継続する。
        runner
            .process(
                40,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                    reason: UserStreamResyncReason::DecodeFailed,
                })),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(
            runner.account_state().sync_state(),
            AccountSyncState::NeedsResync {
                reason: UserStreamResyncReason::DecodeFailed
            }
        );
    }

    #[tokio::test]
    async fn bot_runner_without_auto_sync_does_not_call_account_snapshot() {
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct CountingVenue(Arc<AtomicUsize>);

        impl TradingVenue for CountingVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<CountingVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, CountingVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut runner = BotRunner::new(Noop, CountingVenue(calls.clone()));
        runner
            .process(
                10,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Connected)),
            )
            .await
            .unwrap();
        runner
            .process(
                20,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                    reason: UserStreamResyncReason::TransportError,
                })),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(runner.account_state().needs_resync());
    }

    #[tokio::test]
    async fn bot_runner_retries_auto_sync_after_ambiguous_in_flight_event() {
        use crate::order_domain::{BalanceSnapshot, OrderId, OrderType};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::{OrderStatus, UserOrderUpdate};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct AmbiguousOnceVenue {
            calls: Arc<AtomicUsize>,
            account_state: Arc<std::sync::Mutex<Option<crate::account_state::AccountStateHandle>>>,
        }

        impl TradingVenue for AmbiguousOnceVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
                let handle = self.account_state.lock().unwrap().clone();
                Box::pin(async move {
                    if attempt == 0
                        && let Some(h) = handle
                    {
                        // Simulate an order event arriving while the first snapshot is in-flight
                        h.apply_user_event(
                            &UserEvent::OrderNew(vec![UserOrderUpdate {
                                order_id: OrderId(55),
                                pair: "btc_jpy".into(),
                                side: OrderSide::Buy,
                                order_type: OrderType::Limit,
                                status: OrderStatus::Unfilled,
                                start_amount: Some(literal("0.1")),
                                remaining_amount: Some(literal("0.1")),
                                executed_amount: literal("0"),
                                price: Some(literal("5000000")),
                                average_price: literal("0"),
                                trigger_price: None,
                                post_only: Some(true),
                                user_cancelable: true,
                                ordered_at: 10,
                                executed_at: None,
                                canceled_at: None,
                                expire_at: None,
                                triggered_at: None,
                            }]),
                            Some(10),
                        );
                    }
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("1000"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<AmbiguousOnceVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, AmbiguousOnceVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let holder = Arc::new(std::sync::Mutex::new(None));
        let venue = AmbiguousOnceVenue {
            calls: calls.clone(),
            account_state: holder.clone(),
        };
        let mut runner = BotRunner::new(Noop, venue).with_auto_account_sync(vec!["btc_jpy".into()]);
        *holder.lock().unwrap() = Some(runner.account_state().clone());

        runner
            .process(10, None, BotEvent::Custom(()))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
    }

    #[tokio::test]
    async fn bot_runner_retries_auto_sync_after_transient_error_while_stream_is_connected() {
        use crate::order_domain::{BalanceSnapshot, OrderId};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::UserStreamStatus;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct TransientOnceVenue(Arc<AtomicUsize>);

        impl TradingVenue for TransientOnceVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let call = self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        return Err(TradingVenueError::Unavailable);
                    }
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("1000"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<TransientOnceVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, TransientOnceVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut runner = BotRunner::new(Noop, TransientOnceVenue(calls.clone()))
            .with_auto_account_sync(vec!["btc_jpy".into()]);
        runner
            .process(
                10,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Connected)),
            )
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
    }

    #[tokio::test]
    async fn bot_runner_skips_auto_sync_retry_when_pair_is_synced_during_backoff() {
        use crate::order_domain::{BalanceSnapshot, OrderId};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;

        #[derive(Clone)]
        struct BackoffVenue {
            calls: Arc<AtomicUsize>,
        }

        impl TradingVenue for BackoffVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        return Err(TradingVenueError::Unavailable);
                    }
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("1000"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<BackoffVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, BackoffVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let venue = BackoffVenue {
            calls: calls.clone(),
        };
        let mut runner =
            BotRunner::new(Noop, venue.clone()).with_auto_account_sync(vec!["btc_jpy".into()]);
        let account_state = runner.account_state().clone();
        let waker = std::task::Waker::noop();

        // 初回の自動同期は Unavailable で失敗し、実時間バックオフ待機に入る。
        runner.poll_auto_sync(&waker, false);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 待機中に外部から同期を完了させる。
        assert!(
            account_state
                .ensure_synced(&venue, "btc_jpy")
                .await
                .unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(account_state.is_pair_synced("btc_jpy"));

        // バックオフ明けの再開時に追加の account_snapshot を発行しない。
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        runner.poll_auto_sync(&waker, false);

        // 初回の失敗と外部からの ensure_synced 成功の2回だけ。バックオフ後の自動再試行は不要。
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
    }

    #[tokio::test]
    async fn bot_runner_resyncs_earlier_pairs_after_a_new_resync_trigger_during_retries() {
        use crate::account_state::AccountStateHandle;
        use crate::order_domain::{BalanceSnapshot, OrderId};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::{UserStreamResyncReason, UserStreamStatus};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Clone)]
        struct MultiPairVenue {
            calls: Arc<Mutex<Vec<String>>>,
            dropped_once: Arc<AtomicBool>,
            account_state: Arc<Mutex<Option<AccountStateHandle>>>,
        }

        impl TradingVenue for MultiPairVenue {
            fn account_snapshot<'a>(
                &'a self,
                pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let pair = pair.to_owned();
                self.calls.lock().unwrap().push(pair.clone());
                let dropped_once = self.dropped_once.clone();
                let account_state = self.account_state.lock().unwrap().clone();
                Box::pin(async move {
                    if pair == "eth_jpy" {
                        if !dropped_once.swap(true, Ordering::SeqCst)
                            && let Some(handle) = account_state
                        {
                            handle.apply_user_event(
                                &UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                                    reason: UserStreamResyncReason::DecodeFailed,
                                }),
                                Some(20),
                            );
                        }
                        return Err(TradingVenueError::Unavailable);
                    }
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("1000"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<MultiPairVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, MultiPairVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let holder = Arc::new(Mutex::new(None));
        let venue = MultiPairVenue {
            calls: calls.clone(),
            dropped_once: Arc::new(AtomicBool::new(false)),
            account_state: holder.clone(),
        };
        let mut runner = BotRunner::new(Noop, venue)
            .with_auto_account_sync(vec!["btc_jpy".into(), "eth_jpy".into()]);
        *holder.lock().unwrap() = Some(runner.account_state().clone());

        runner
            .process(
                10,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Connected)),
            )
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|pair| pair.as_str() == "btc_jpy")
                .count(),
            2
        );
        assert_eq!(
            calls
                .iter()
                .filter(|pair| pair.as_str() == "eth_jpy")
                .count(),
            5
        );
        assert!(runner.account_state().is_pair_synced("btc_jpy"));
        assert!(!runner.account_state().is_pair_synced("eth_jpy"));
    }

    #[tokio::test]
    async fn bot_runner_bounds_replay_retries_when_ambiguous_events_continue() {
        use crate::account_state::AccountStateHandle;
        use crate::order_domain::{BalanceSnapshot, OrderId};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::UserStreamStatus;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct AmbiguousSecondPairVenue {
            calls: Arc<Mutex<Vec<String>>>,
            account_state: Arc<Mutex<Option<AccountStateHandle>>>,
        }

        impl TradingVenue for AmbiguousSecondPairVenue {
            fn account_snapshot<'a>(
                &'a self,
                pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let pair = pair.to_owned();
                self.calls.lock().unwrap().push(pair.clone());
                let account_state = self.account_state.lock().unwrap().clone();
                Box::pin(async move {
                    if pair == "eth_jpy"
                        && let Some(handle) = account_state
                    {
                        // スナップショット取得中に対象ペアのベース資産が更新され、この同期は曖昧になる。
                        handle.apply_user_event(
                            &UserEvent::BalanceUpdated(vec![BalanceSnapshot {
                                asset: "eth".into(),
                                free_amount: literal("500"),
                                locked_amount: literal("0"),
                                onhand_amount: literal("500"),
                            }]),
                            Some(20),
                        );
                    }
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("1000"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<AmbiguousSecondPairVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, AmbiguousSecondPairVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let holder = Arc::new(Mutex::new(None));
        let venue = AmbiguousSecondPairVenue {
            calls: calls.clone(),
            account_state: holder.clone(),
        };
        let mut runner = BotRunner::new(Noop, venue)
            .with_auto_account_sync(vec!["btc_jpy".into(), "eth_jpy".into()]);
        *holder.lock().unwrap() = Some(runner.account_state().clone());

        runner
            .process(
                10,
                None,
                BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Connected)),
            )
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|pair| pair.as_str() == "btc_jpy")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|pair| pair.as_str() == "eth_jpy")
                .count(),
            12
        );
        assert!(!runner.account_state().is_synced());
    }

    #[tokio::test]
    async fn bot_runner_reconciles_queued_user_events_before_auto_sync_completes() {
        use crate::order_domain::{BalanceSnapshot, OpenOrder, OrderId, OrderType};
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use crate::user_event::{OrderStatus, UserOrderUpdate};

        #[derive(Clone)]
        struct SnapshotVenue;
        impl TradingVenue for SnapshotVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                Box::pin(async {
                    Ok(AccountSnapshot {
                        open_orders: vec![OpenOrder {
                            order_id: OrderId(88),
                            pair: "btc_jpy".into(),
                            side: OrderSide::Buy,
                            order_type: OrderType::Limit,
                            remaining_amount: literal("0.5"),
                            price: Some(literal("5000000")),
                            post_only: Some(true),
                        }],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("750"),
                            locked_amount: literal("250"),
                            onhand_amount: literal("1000"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct Noop;
        impl BotStrategy<SnapshotVenue> for Noop {
            type CustomEvent = ();
            type Error = String;
            async fn handle_event(
                &mut self,
                _: BotEvent<Self::CustomEvent>,
                _: &BotContext<Self::CustomEvent, SnapshotVenue>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let mut runner =
            BotRunner::new(Noop, SnapshotVenue).with_auto_account_sync(vec!["btc_jpy".into()]);

        runner
            .process(
                10,
                None,
                BotEvent::User(UserEvent::OrderNew(vec![UserOrderUpdate {
                    order_id: OrderId(88),
                    pair: "btc_jpy".into(),
                    side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                    status: OrderStatus::Unfilled,
                    start_amount: Some(literal("1.0")),
                    remaining_amount: Some(literal("1.0")),
                    executed_amount: literal("0"),
                    price: Some(literal("5000000")),
                    average_price: literal("0"),
                    trigger_price: None,
                    post_only: Some(true),
                    user_cancelable: true,
                    ordered_at: 5,
                    executed_at: None,
                    canceled_at: None,
                    expire_at: None,
                    triggered_at: None,
                }])),
            )
            .await
            .unwrap();

        assert!(runner.account_state().is_pair_synced("btc_jpy"));
        assert_eq!(
            runner
                .account_state()
                .open_order(OrderId(88))
                .unwrap()
                .remaining_amount(),
            literal("0.5")
        );
    }

    #[tokio::test]
    async fn live_actor_reconciles_channel_queued_user_events_during_handler_wait() {
        use crate::order_domain::BalanceSnapshot;
        use crate::trading_venue::{
            AccountSnapshot, PlacedOrder, PlacementRequest, TradingVenueError, TradingVenueFuture,
        };
        use tokio::sync::Notify;

        #[derive(Clone)]
        struct LiveMockVenue;
        impl TradingVenue for LiveMockVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                Box::pin(async {
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![BalanceSnapshot {
                            asset: "jpy".into(),
                            free_amount: literal("900"),
                            locked_amount: literal("0"),
                            onhand_amount: literal("900"),
                        }],
                        query: None,
                    })
                })
            }
            fn place_order(
                &self,
                _request: PlacementRequest,
            ) -> TradingVenueFuture<'_, PlacedOrder> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
            fn cancel_orders<'a>(
                &'a self,
                _pair: &'a str,
                _order_ids: Vec<OrderId>,
            ) -> TradingVenueFuture<'a, crate::trading_venue::CancelOrdersResult> {
                Box::pin(async { Err(TradingVenueError::Unavailable) })
            }
        }

        struct BlockingStrategy {
            entered: Arc<Notify>,
            release: Arc<Notify>,
            synced_done: Arc<Notify>,
        }

        impl BotStrategy<LiveMockVenue> for BlockingStrategy {
            type CustomEvent = ();
            type Error = String;

            async fn handle_event(
                &mut self,
                event: BotEvent<Self::CustomEvent>,
                ctx: &BotContext<Self::CustomEvent, LiveMockVenue>,
            ) -> Result<(), Self::Error> {
                if matches!(event, BotEvent::Custom(())) {
                    self.entered.notify_one();
                    // Wait until an older BalanceUpdated is pushed into the MPSC channel
                    self.release.notified().await;
                    // Perform sync while the older BalanceUpdated is still sitting in event_rx
                    ctx.account_state()
                        .sync(ctx.venue(), "btc_jpy")
                        .await
                        .map_err(|e| format!("{e:?}"))?;
                    self.synced_done.notify_one();
                }
                Ok(())
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let synced_done = Arc::new(Notify::new());
        let runtime = BitbankBotBuilder::new(
            BlockingStrategy {
                entered: entered.clone(),
                release: release.clone(),
                synced_done: synced_done.clone(),
            },
            LiveMockVenue,
        )
        .spawn();

        let account_state = runtime.account_state().clone();
        let sender = runtime.event_sender();
        sender.send(BotEvent::Custom(())).await.unwrap();
        entered.notified().await;

        // While handler is suspended (event_rx.recv() disabled), send an older BalanceUpdated.
        // LiveUserEventObserver applies it immediately before it sits in the MPSC channel.
        sender
            .send(BotEvent::User(UserEvent::BalanceUpdated(vec![
                BalanceSnapshot {
                    asset: "jpy".into(),
                    free_amount: literal("100"),
                    locked_amount: literal("0"),
                    onhand_amount: literal("100"),
                },
            ])))
            .await
            .unwrap();
        assert_eq!(
            account_state.balance("jpy").unwrap().free_amount,
            literal("100")
        );

        // Allow handler to run sync() -> gets newer balance 900, then exits and drains event_rx.
        release.notify_one();
        synced_done.notified().await;
        runtime.shutdown().await.unwrap();

        // The older BalanceUpdated drained from event_rx must NOT overwrite the newer 900 snapshot.
        assert_eq!(
            account_state.balance("jpy").unwrap().free_amount,
            literal("900")
        );
        assert!(account_state.is_pair_synced("btc_jpy"));
    }
}

/// 記録セッション内の入力を識別するセッションIDとsequence。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputId {
    pub session_id: String,
    pub sequence: u64,
}

/// 予約APIの入力・ライフサイクルエラー。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleError {
    NotReplay,
    Past,
    Closed,
    Overflow,
    Limit,
}

/// 予約の識別子はレコーダーとは独立したランナー内の単調採番。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScheduledEventInfo {
    pub id: u64,
    pub scheduled_at_ms: i64,
    pub execute_at_ms: i64,
    pub input_id: Option<InputId>,
}
struct ScheduledEvent<C> {
    info: ScheduledEventInfo,
    event: C,
}

#[derive(Debug)]
pub enum BotRunError<E> {
    TimeReversed,
    Venue(crate::trading_venue::TradingVenueError),
    Strategy(E),
    DerivedLimit,
    ScheduledLimit,
    ScheduleIdOverflow,
    DeliveryLimit,
    Stopped,
}

impl<E> BotRunError<E> {
    fn reason_code(&self) -> &'static str {
        match self {
            Self::TimeReversed => "time_reversed",
            Self::Venue(e) => crate::error_diagnostics::venue(e).0,
            Self::Strategy(_) => "strategy_error",
            Self::DerivedLimit => "derived_limit",
            Self::ScheduledLimit => "scheduled_limit",
            Self::ScheduleIdOverflow => "schedule_id_overflow",
            Self::DeliveryLimit => "delivery_limit",
            Self::Stopped => "stopped",
        }
    }
}

/// 市場受信、venue内部期限、逐次の戦略配送を管理するランナー。
/// 模擬操作を待つ間も市場はvenueへ登録するが、戦略ハンドラーは同時実行しない。
/// 詳しい実行手順は `docs/offline-replay.md` を参照。
struct QueuedEvent<C> {
    source_span: tracing::Span,
    received_at_ms: i64,
    event: BotEvent<C>,
    input_id: Option<InputId>,
    market_id: Option<u64>,
    derived: bool,
    recovery: bool,
}

struct ActiveHandler<S: BotStrategy<V>, V: TradingVenue> {
    future: std::pin::Pin<Box<dyn std::future::Future<Output = (S, Result<(), S::Error>)> + Send>>,
    pending: std::sync::Arc<std::sync::Mutex<Pending<S::CustomEvent>>>,
    input_id: Option<InputId>,
    market_id: Option<u64>,
    recovery: bool,
    replay: bool,
}

struct RunnerWake(std::sync::Arc<tokio::sync::Notify>);
impl std::task::Wake for RunnerWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.notify_one();
    }
    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.0.notify_one();
    }
}

/// 口座スナップショット再取得で回復し得るエラーか。
///
/// 認証・入力・レスポンス変換の失敗は同じ要求を繰り返しても回復しないため、
/// 自動同期のバックオフ再試行の対象に含めない。
fn is_retryable_auto_sync_error(error: &crate::trading_venue::TradingVenueError) -> bool {
    use crate::trading_venue::TradingVenueError;
    use crypto_botters::bitbank::BitbankHandleError as BitbankError;

    match error {
        TradingVenueError::Unavailable => true,
        // 通信・HTTP応答の取得失敗は詳細な取引所エラーを持たずに返る。
        TradingVenueError::Bitbank(None) => true,
        TradingVenueError::Bitbank(Some(error)) => matches!(
            error,
            BitbankError::RequestLimitExceeded(_)
                | BitbankError::RequestTooFrequent(_)
                | BitbankError::TimeoutWaitingForResponse(_)
                | BitbankError::SystemError(_)
                | BitbankError::SystemMaintenance(_)
                | BitbankError::ServerIsBusy(_)
        ),
        TradingVenueError::Numeric(_)
        | TradingVenueError::Parse(_)
        | TradingVenueError::Paper(_)
        | TradingVenueError::InvalidCancelOrderCount(_)
        | TradingVenueError::StatePoisoned => false,
    }
}

/// 再接続・欠落通知で同期済みペアが失効し、走査を先頭からやり直す必要があるか。
///
/// 曖昧な in-flight イベントによる `Unsynced` は現在のペアだけを再試行すればよく、
/// 再同期トリガーによる `NeedsResync` と区別する。
fn auto_sync_sweep_needs_restart(
    account_state: &crate::account_state::AccountStateHandle,
    pairs: &[String],
    pair_index: usize,
) -> bool {
    matches!(
        account_state.sync_state(),
        crate::account_state::AccountSyncState::NeedsResync { .. }
    ) && pairs[..pair_index]
        .iter()
        .any(|pair| !account_state.is_pair_synced(pair))
}

pub struct BotRunner<S: BotStrategy<V>, V: TradingVenue> {
    strategy: Option<S>,
    active: Option<ActiveHandler<S, V>>,
    delivery: std::collections::VecDeque<QueuedEvent<S::CustomEvent>>,
    venue: V,
    account_state: crate::account_state::AccountStateHandle,
    auto_sync_pairs: Vec<String>,
    auto_sync_pending: bool,
    auto_sync_trigger: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pending_sync: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
    last_time: Option<i64>,
    simulation_mode: bool,
    replay_clock: std::sync::Arc<std::sync::atomic::AtomicI64>,
    wake: std::sync::Arc<tokio::sync::Notify>,
    derived_count: usize,
    pub derived_limit: usize,
    /// 戦略待機中に配送を保留する入力の最大件数。
    pub delivery_limit: usize,
    /// 未実行予約数と、同一時刻での内部実行数の上限。
    pub scheduled_limit: usize,
    scheduled: std::collections::BTreeMap<(i64, u64), ScheduledEvent<S::CustomEvent>>,
    next_scheduled_id: u64,
    scheduled_tick: Option<(i64, usize)>,
}
impl<S: BotStrategy<V>, V: TradingVenue> Drop for BotRunner<S, V> {
    fn drop(&mut self) {
        self.venue.set_replay_waker(None);
        self.venue.set_replay_driver(false);
    }
}
impl<S: BotStrategy<V>, V: TradingVenue> BotRunner<S, V> {
    pub fn new(strategy: S, venue: V) -> Self {
        Self {
            strategy: Some(strategy),
            active: None,
            delivery: Default::default(),
            venue,
            account_state: crate::account_state::AccountStateHandle::new(),
            auto_sync_pairs: Vec::new(),
            auto_sync_pending: false,
            auto_sync_trigger: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending_sync: None,
            last_time: None,
            simulation_mode: false,
            replay_clock: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            wake: std::sync::Arc::new(tokio::sync::Notify::new()),
            derived_count: 0,
            derived_limit: 10_000,
            delivery_limit: 10_000,
            scheduled_limit: 10_000,
            scheduled: Default::default(),
            next_scheduled_id: 0,
            scheduled_tick: None,
        }
    }
    /// ローカル口座・注文状態キャッシュの保持上限を設定する。
    pub fn with_account_state_config(
        mut self,
        config: crate::account_state::AccountStateConfig,
    ) -> Self {
        self.account_state = crate::account_state::AccountStateHandle::with_config(config);
        self
    }
    /// 起動時およびストリーム接続・再接続・イベント欠落時に、指定ペアの
    /// `account_snapshot` を自動取得してローカル口座・注文状態キャッシュを同期する。
    pub fn with_auto_account_sync(mut self, pairs: Vec<String>) -> Self {
        self.auto_sync_pending = !pairs.is_empty();
        self.auto_sync_pairs = pairs;
        self
    }
    pub fn account_state(&self) -> &crate::account_state::AccountStateHandle {
        &self.account_state
    }
    pub fn venue(&self) -> &V {
        &self.venue
    }
    pub fn pending_scheduled(&self) -> Vec<ScheduledEventInfo> {
        self.scheduled.values().map(|e| e.info.clone()).collect()
    }
    pub fn pending_delivery_count(&self) -> usize {
        self.delivery.len()
    }
    /// 全追加経路で、退避・復元分を含む最終保留数を事前検証する。
    fn ensure_delivery_capacity(&self, additional: usize) -> Result<(), BotRunError<S::Error>> {
        if self
            .delivery
            .len()
            .checked_add(additional)
            .is_none_or(|len| len > self.delivery_limit)
        {
            return Err(BotRunError::DeliveryLimit);
        }
        Ok(())
    }
    pub fn handler_pending(&self) -> bool {
        self.active.is_some()
    }
    pub fn now_ms(&self) -> Option<i64> {
        self.last_time
    }
    pub fn next_scheduled_time(&self) -> Option<i64> {
        self.scheduled.first_key_value().map(|(key, _)| key.0)
    }
    pub fn next_internal_time(&self) -> Option<i64> {
        self.next_scheduled_time()
            .into_iter()
            .chain(self.venue.next_internal_time())
            .min()
            .map(|t| self.last_time.map_or(t, |now| now.max(t)))
    }
    fn observe_user_event(&mut self, event: &BotEvent<S::CustomEvent>, received_at_ms: i64) {
        if let BotEvent::User(user_event) = event {
            self.account_state
                .apply_user_event(user_event, Some(received_at_ms));
            if !self.auto_sync_pairs.is_empty()
                && matches!(
                    user_event,
                    UserEvent::StreamStatus(
                        crate::user_event::UserStreamStatus::Connected
                            | crate::user_event::UserStreamStatus::Reconnected { .. }
                            | crate::user_event::UserStreamStatus::EventDropped { .. }
                    )
                )
            {
                self.auto_sync_pending = true;
            }
        }
    }
    pub(crate) fn drain_venue_user_events(
        &mut self,
        recovery: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        let events = self.venue.drain_user_events();
        if events.is_empty() {
            return Ok(());
        }
        self.ensure_delivery_capacity(events.len())?;
        let recorder = self.venue.recorder();
        for (received_at_ms, user_event) in events {
            if let Some(recorder) = &recorder {
                let context = crate::execution_recording::RecordingContext {
                    event_time_ms: self.last_time.or(Some(received_at_ms)),
                    ..Default::default()
                };
                crate::execution_recording::sync_scope(context, || {
                    recorder.record_lazy("input_registered", || {
                        serde_json::json!({
                            "received_at_ms": received_at_ms,
                            "input_id": Option::<InputId>::None,
                            "market_event_id": Option::<u64>::None,
                            "user_event": true
                        })
                    })
                });
            }
            let event = BotEvent::User(user_event);
            self.observe_user_event(&event, received_at_ms);
            self.delivery.push_back(QueuedEvent {
                source_span: tracing::Span::current(),
                received_at_ms,
                event,
                input_id: None,
                market_id: None,
                derived: false,
                recovery,
            });
        }
        Ok(())
    }
    fn poll_auto_sync(&mut self, waker: &std::task::Waker, replay: bool) {
        loop {
            if self
                .auto_sync_trigger
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.auto_sync_pending = true;
            }
            if self.pending_sync.is_none()
                && self.auto_sync_pending
                && !self.auto_sync_pairs.is_empty()
            {
                const MAX_AMBIGUOUS_SYNC_ATTEMPTS: usize = 3;
                self.auto_sync_pending = false;
                let venue = self.venue.strategy_view();
                let account_state = self.account_state.clone();
                let pairs = self.auto_sync_pairs.clone();
                self.pending_sync = Some(Box::pin(
                    async move {
                        const INITIAL_RETRY_DELAY: std::time::Duration =
                            std::time::Duration::from_secs(1);
                        const MAX_RETRY_DELAY: std::time::Duration =
                            std::time::Duration::from_secs(30);
                        // replayは実時間で待てず、永続的な失敗をそのまま無限に再試行すると
                        // 呼び出し元へ戻れなくなるため、再接続イベントを待つ回数を有限にする。
                        const MAX_REPLAY_RETRY_ROUNDS: usize = 3;

                        let mut pair_index = 0;
                        let mut retry_delay = INITIAL_RETRY_DELAY;
                        let mut replay_retry_rounds = 0;
                        loop {
                            // 再接続・欠落通知は同期済みペアを失効させる。後続ペアの
                            // 再試行を続ける前に、失効した先行ペアから走査をやり直す。
                            if auto_sync_sweep_needs_restart(&account_state, &pairs, pair_index) {
                                pair_index = 0;
                            }
                            let mut retry = false;
                            'pairs: while pair_index < pairs.len() {
                                let pair = &pairs[pair_index];
                                if account_state.is_pair_synced(pair) {
                                    pair_index += 1;
                                    continue 'pairs;
                                }
                                for attempt in 1..=MAX_AMBIGUOUS_SYNC_ATTEMPTS {
                                    tracing::debug!(
                                        event = "account_state_sync_started",
                                        pair = %crate::telemetry::safe(pair),
                                        attempt
                                    );
                                    match account_state.ensure_synced(&venue, pair).await {
                                        Ok(_) if account_state.is_pair_synced(pair) => {
                                            tracing::debug!(
                                                event = "account_state_sync_finished",
                                                pair = %crate::telemetry::safe(pair),
                                                attempt
                                            );
                                            pair_index += 1;
                                            continue 'pairs;
                                        }
                                        Ok(_) => {
                                            if attempt < MAX_AMBIGUOUS_SYNC_ATTEMPTS {
                                                tracing::debug!(
                                                    event = "account_state_sync_retrying",
                                                    pair = %crate::telemetry::safe(pair),
                                                    attempt,
                                                    max_attempts = MAX_AMBIGUOUS_SYNC_ATTEMPTS,
                                                    reason_code = "ambiguous_in_flight_events"
                                                );
                                                if !replay {
                                                    tokio::time::sleep(
                                                        std::time::Duration::from_millis(
                                                            50 * attempt as u64,
                                                        ),
                                                    )
                                                    .await;
                                                }
                                                continue;
                                            }
                                            let can_retry = account_state.stream_connected()
                                                && (!replay
                                                    || replay_retry_rounds
                                                        < MAX_REPLAY_RETRY_ROUNDS);
                                            if can_retry {
                                                tracing::warn!(
                                                    event = "account_state_sync_failed",
                                                    pair = %crate::telemetry::safe(pair),
                                                    reason_code = "ambiguous_in_flight_events",
                                                    action = "retry_later",
                                                    retry_delay_ms = if replay {
                                                        0
                                                    } else {
                                                        retry_delay.as_millis() as u64
                                                    }
                                                );
                                            } else {
                                                tracing::warn!(
                                                    event = "account_state_sync_failed",
                                                    pair = %crate::telemetry::safe(pair),
                                                    reason_code = "ambiguous_in_flight_events",
                                                    action = "keep_unsynced"
                                                );
                                            }
                                            retry = can_retry;
                                            break 'pairs;
                                        }
                                        Err(err) => {
                                            let (reason_code, _, _) =
                                                crate::error_diagnostics::venue(&err);
                                            let can_retry = is_retryable_auto_sync_error(&err)
                                                && account_state.stream_connected()
                                                && (!replay
                                                    || replay_retry_rounds
                                                        < MAX_REPLAY_RETRY_ROUNDS);
                                            if can_retry {
                                                tracing::warn!(
                                                    event = "account_state_sync_failed",
                                                    pair = %crate::telemetry::safe(pair),
                                                    reason_code,
                                                    action = "retry_later",
                                                    retry_delay_ms = if replay {
                                                        0
                                                    } else {
                                                        retry_delay.as_millis() as u64
                                                    }
                                                );
                                            } else {
                                                tracing::warn!(
                                                    event = "account_state_sync_failed",
                                                    pair = %crate::telemetry::safe(pair),
                                                    reason_code,
                                                    action = "keep_unsynced"
                                                );
                                            }
                                            retry = can_retry;
                                            break 'pairs;
                                        }
                                    }
                                }
                            }
                            if !retry {
                                return;
                            }
                            // 対象ペアの照会中に再接続・欠落通知が届いた場合は、
                            // バックオフを待たずに失効した先行ペアへ戻る。
                            if auto_sync_sweep_needs_restart(&account_state, &pairs, pair_index) {
                                pair_index = 0;
                                continue;
                            }
                            if replay {
                                replay_retry_rounds += 1;
                                tokio::task::yield_now().await;
                            } else {
                                let mut revisions = account_state.subscribe_revision();
                                let sleep = tokio::time::sleep(retry_delay);
                                tokio::pin!(sleep);
                                let connected = loop {
                                    tokio::select! {
                                        _ = &mut sleep => {
                                            break account_state.stream_connected();
                                        }
                                        changed = revisions.changed() => {
                                            if changed.is_err() {
                                                break false;
                                            }
                                            let _ = revisions.borrow_and_update();
                                            if !account_state.stream_connected() {
                                                break false;
                                            }
                                        }
                                    }
                                };
                                if !connected {
                                    return;
                                }
                                retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                            }
                            if !account_state.stream_connected() {
                                return;
                            }
                        }
                    }
                    .in_current_span(),
                ));
            }
            let Some(sync_fut) = self.pending_sync.as_mut() else {
                return;
            };
            let context = crate::execution_recording::RecordingContext {
                event_time_ms: Some(
                    self.last_time
                        .unwrap_or_else(|| crate::execution_recording::timestamp_ms() as i64),
                ),
                replay_clock: self.last_time.map(|_| self.replay_clock.clone()),
                ..Default::default()
            };
            let polled = crate::execution_recording::sync_scope(context, || {
                use std::future::Future;
                let mut cx = std::task::Context::from_waker(waker);
                if replay {
                    std::pin::pin!(tokio::task::unconstrained(sync_fut.as_mut())).poll(&mut cx)
                } else {
                    sync_fut.as_mut().poll(&mut cx)
                }
            });
            match polled {
                std::task::Poll::Ready(()) => {
                    self.pending_sync = None;
                    if !self.auto_sync_pending {
                        return;
                    }
                }
                std::task::Poll::Pending => return,
            }
        }
    }
    /// 現時刻で戦略をpollし、模擬注文待ちの場合だけ呼出元へ制御を戻す。
    /// 通常のasync処理は従来どおり時刻を固定して完了を待つ。
    pub async fn poll_replay(&mut self) -> Result<(), BotRunError<S::Error>> {
        self.venue.set_replay_driver(true);
        self.drain_venue_user_events(false)?;
        let waker = std::task::Waker::from(std::sync::Arc::new(RunnerWake(self.wake.clone())));
        self.venue.set_replay_waker(Some(waker.clone()));
        self.poll_auto_sync(&waker, true);
        if self.active.is_none() && self.delivery.is_empty() && self.pending_sync.is_none() {
            return Ok(());
        }
        loop {
            self.drain_venue_user_events(false)?;
            self.poll_auto_sync(&waker, true);
            self.start_handler(true)?;
            self.poll_auto_sync(&waker, true);
            if self.active.is_none() && self.pending_sync.is_none() {
                return Ok(());
            }
            if self.active.is_some() {
                let polled = self.poll_active(&mut std::task::Context::from_waker(&waker));
                if let std::task::Poll::Ready((strategy, result)) = polled {
                    self.strategy = Some(strategy);
                    self.finish_handler(result)?;
                    continue;
                }
            }
            // 模擬操作が登録済みでも、戦略の子タスクが未実行の場合がある。
            // 時計を進める前に実行機会を与え、同時刻の要求を登録させる。
            tokio::task::yield_now().await;
            self.poll_auto_sync(&waker, true);
            if self.active.is_some()
                && let std::task::Poll::Ready((strategy, result)) =
                    self.poll_active(&mut std::task::Context::from_waker(&waker))
            {
                self.strategy = Some(strategy);
                self.finish_handler(result)?;
                continue;
            }
            if self.active.is_none() && self.pending_sync.is_none() {
                return Ok(());
            }
            if self.venue.next_internal_time().is_some() || self.venue.has_pending_operations() {
                return Ok(());
            }
            self.wake.notified().await;
        }
    }
    pub async fn process_next_internal(
        &mut self,
        recovery: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        let Some(time) = self.next_internal_time() else {
            return Ok(());
        };
        self.advance_time(time)?;
        // 同時刻はvenue内部処理、戦略予約の順。市場入力は呼出元で先に処理する。
        self.venue
            .process_internal_events(time)
            .map_err(BotRunError::Venue)?;
        self.drain_venue_user_events(recovery)?;
        if self.next_scheduled_time().is_some_and(|t| t <= time) {
            self.enqueue_next_scheduled(recovery)?;
        }
        self.poll_replay().await
    }
    fn enqueue_next_scheduled(&mut self, recovery: bool) -> Result<(), BotRunError<S::Error>> {
        let Some((&(time, _), _)) = self.scheduled.first_key_value() else {
            return Ok(());
        };
        // 容量不足なら予約を消費せず、終了結果で未実行として追跡できるようにする。
        self.ensure_delivery_capacity(1)?;
        let time = self.last_time.map_or(time, |now| now.max(time));
        let count = match self.scheduled_tick {
            Some((tick, count)) if tick == time => count,
            _ => 0,
        };
        if count >= self.scheduled_limit {
            return Err(BotRunError::ScheduledLimit);
        }
        self.scheduled_tick = Some((time, count + 1));
        let (_, entry) = self.scheduled.pop_first().unwrap();
        if let Some(r) = self.venue.recorder() {
            r.record_lazy(
                "scheduled_event_executed",
                || serde_json::json!({"event":entry.info,"executed_at_ms":time}),
            );
        }
        self.delivery.push_back(QueuedEvent {
            source_span: tracing::Span::current(),
            received_at_ms: entry.info.execute_at_ms,
            event: BotEvent::Custom(entry.event),
            input_id: entry.info.input_id,
            market_id: None,
            derived: false,
            recovery,
        });
        Ok(())
    }
    pub async fn process_next_scheduled(
        &mut self,
        recovery: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        let Some(time) = self.next_scheduled_time() else {
            return Ok(());
        };
        self.advance_time(self.last_time.map_or(time, |now| now.max(time)))?;
        self.enqueue_next_scheduled(recovery)?;
        self.drive_direct(true).await
    }
    fn record_settlement(&self) {
        self.venue.record_paper_settlement();
    }
    pub fn advance_time(&mut self, time_ms: i64) -> Result<(), BotRunError<S::Error>> {
        if self.last_time.is_some_and(|t| time_ms < t) {
            return Err(BotRunError::TimeReversed);
        }
        self.venue
            .advance_replay_time(time_ms)
            .map_err(BotRunError::Venue)?;
        self.last_time = Some(time_ms);
        self.replay_clock
            .store(time_ms, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn ingest(
        &mut self,
        input_id: Option<InputId>,
        event: BotEvent<S::CustomEvent>,
        recovery: bool,
        inherited_market_id: Option<u64>,
        derived: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        self.ingest_inner(
            input_id,
            event,
            recovery,
            inherited_market_id,
            derived,
            true,
        )
    }
    fn ingest_inner(
        &mut self,
        input_id: Option<InputId>,
        event: BotEvent<S::CustomEvent>,
        recovery: bool,
        inherited_market_id: Option<u64>,
        derived: bool,
        observe_user: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        self.ensure_delivery_capacity(1)?;
        let recorder = self.venue.recorder();
        let market_id = if matches!(event, BotEvent::Market(_)) {
            recorder.as_ref().map(|r| r.next_id())
        } else {
            inherited_market_id
        };
        let received_at_ms = self
            .last_time
            .unwrap_or_else(|| crate::execution_recording::timestamp_ms() as i64);
        let recording_context = crate::execution_recording::RecordingContext {
            event_time_ms: Some(received_at_ms),
            market_event_id: market_id,
            input_id: input_id.clone(),
            ..Default::default()
        };
        crate::execution_recording::sync_scope(recording_context, || {
            if !self.simulation_mode
                && let BotEvent::Market(market) = &event
            {
                if recovery {
                    self.venue.on_market_event_recovering(market)
                } else {
                    self.venue.on_market_event(market)
                }
                .map_err(BotRunError::Venue)?;
            }
            if let Some(r) = recorder {
                r.record_lazy("input_registered", || serde_json::json!({"received_at_ms":received_at_ms,"input_id":input_id,"market_event_id":market_id}));
            }
            Ok::<(), BotRunError<S::Error>>(())
        })?;
        if observe_user {
            self.observe_user_event(&event, received_at_ms);
        }
        self.delivery.push_back(QueuedEvent {
            source_span: tracing::Span::current(),
            received_at_ms,
            event,
            input_id,
            market_id,
            derived,
            recovery,
        });
        if !self.simulation_mode {
            self.drain_venue_user_events(recovery)?;
        }
        Ok(())
    }
    /// シミュレータで適用済みの市場情報を、元の受信時刻を保持して配送する。
    pub(crate) fn enqueue_simulation_delivery(
        &mut self,
        received_at_ms: i64,
        input_id: Option<InputId>,
        market_id: Option<u64>,
        event: BotEvent<S::CustomEvent>,
        recovery: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        self.ensure_delivery_capacity(1)?;
        self.simulation_mode = true;
        if let Some(recorder) = self.venue.recorder() {
            let context = crate::execution_recording::RecordingContext {
                event_time_ms: self.last_time,
                input_id: input_id.clone(),
                market_event_id: market_id,
                ..Default::default()
            };
            crate::execution_recording::sync_scope(context, || {
                recorder.record_lazy("input_registered", || serde_json::json!({
                "received_at_ms":received_at_ms,"input_id":input_id,"market_event_id":market_id
            }))
            });
        }
        self.observe_user_event(&event, received_at_ms);
        self.delivery.push_back(QueuedEvent {
            source_span: tracing::Span::current(),
            received_at_ms,
            input_id,
            event,
            market_id,
            derived: false,
            recovery,
        });
        Ok(())
    }

    /// 市場を現在の受信時刻で登録し、戦略が模擬操作待ちなら配送を保留する。
    /// このメソッド自身は将来の期限へ時計を進めない。
    pub async fn submit_replay(
        &mut self,
        time_ms: i64,
        input_id: Option<InputId>,
        event: BotEvent<S::CustomEvent>,
        recovery: bool,
    ) -> Result<(), BotRunError<S::Error>> {
        self.advance_time(time_ms)?;
        self.ingest(input_id, event, recovery, None, false)?;
        self.poll_replay().await
    }
    /// 直接入力を処理する。待機する模擬操作の期限も駆動するため、途中の入力が
    /// あり得る収録データにはsubmit_replayを使うrun_replayを選ぶ。
    pub async fn process(
        &mut self,
        time_ms: i64,
        input_id: Option<InputId>,
        event: BotEvent<S::CustomEvent>,
    ) -> Result<(), BotRunError<S::Error>> {
        self.submit_replay(time_ms, input_id, event, false).await?;
        self.drive_direct(true).await
    }
    pub async fn process_recovering(
        &mut self,
        time_ms: i64,
        input_id: Option<InputId>,
        event: BotEvent<S::CustomEvent>,
    ) -> Result<(), BotRunError<S::Error>> {
        self.submit_replay(time_ms, input_id, event, true).await?;
        self.drive_direct(true).await
    }
    fn poll_live(&mut self) -> Result<(), BotRunError<S::Error>> {
        self.venue.set_replay_driver(false);
        let waker = std::task::Waker::from(std::sync::Arc::new(RunnerWake(self.wake.clone())));
        self.venue.set_replay_waker(Some(waker.clone()));
        loop {
            self.drain_venue_user_events(true)?;
            self.poll_auto_sync(&waker, false);
            self.start_handler(false)?;
            self.poll_auto_sync(&waker, false);
            if self.active.is_none() {
                return Ok(());
            }
            match self.poll_active(&mut std::task::Context::from_waker(&waker)) {
                std::task::Poll::Ready((strategy, result)) => {
                    self.strategy = Some(strategy);
                    self.finish_handler(result)?;
                }
                std::task::Poll::Pending => return Ok(()),
            }
        }
    }
    async fn drive_direct(&mut self, replay: bool) -> Result<(), BotRunError<S::Error>> {
        struct ReleaseDriver<V: TradingVenue>(V);
        impl<V: TradingVenue> Drop for ReleaseDriver<V> {
            fn drop(&mut self) {
                self.0.set_replay_driver(false);
                self.0.set_replay_waker(None);
            }
        }
        let _release = ReleaseDriver(self.venue.clone());
        if replay {
            self.poll_replay().await?;
            while self.active.is_some() || self.pending_sync.is_some() {
                let Some(t) = self.venue.next_internal_time() else {
                    break;
                };
                self.advance_time(t)?;
                self.venue
                    .process_internal_events(t)
                    .map_err(BotRunError::Venue)?;
                self.drain_venue_user_events(false)?;
                self.poll_replay().await?;
            }
            return Ok(());
        }
        let waker = std::task::Waker::from(std::sync::Arc::new(RunnerWake(self.wake.clone())));
        loop {
            self.drain_venue_user_events(false)?;
            self.poll_auto_sync(&waker, false);
            self.start_handler(false)?;
            self.poll_auto_sync(&waker, false);
            if self.active.is_none() {
                return Ok(());
            }
            let (strategy, result) = std::future::poll_fn(|cx| self.poll_active(cx)).await;
            self.strategy = Some(strategy);
            self.finish_handler(result)?;
        }
    }
    fn poll_active(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<(S, Result<(), S::Error>)> {
        let active = self.active.as_mut().expect("active handler");
        let context = crate::execution_recording::RecordingContext {
            event_time_ms: Some(
                self.last_time
                    .unwrap_or_else(|| crate::execution_recording::timestamp_ms() as i64),
            ),
            market_event_id: active.market_id,
            input_id: active.input_id.clone(),
            replay_clock: self.last_time.map(|_| self.replay_clock.clone()),
            ..Default::default()
        };
        crate::execution_recording::sync_scope(context, || {
            // Tokioの協調実行budget切れを、模擬操作待ちと取り違えて時計を進めない。
            // backtestの同時刻処理は実時間スケジューラのbudgetに依存させない。
            if active.replay {
                use std::future::Future;
                std::pin::pin!(tokio::task::unconstrained(active.future.as_mut())).poll(cx)
            } else {
                active.future.as_mut().poll(cx)
            }
        })
    }
    fn start_handler(&mut self, replay: bool) -> Result<(), BotRunError<S::Error>> {
        if self.active.is_some() {
            return Ok(());
        }
        let Some(entry) = self.delivery.front() else {
            return Ok(());
        };
        let next_count = if entry.derived {
            self.derived_count
                .checked_add(1)
                .ok_or(BotRunError::DerivedLimit)?
        } else {
            1
        };
        if next_count > self.derived_limit.saturating_add(1) {
            return Err(BotRunError::DerivedLimit);
        }
        if self.strategy.is_none() {
            return Err(BotRunError::Stopped);
        }
        let entry = self.delivery.pop_front().unwrap();
        self.derived_count = next_count;
        let pending = std::sync::Arc::new(std::sync::Mutex::new(Pending {
            queue: Default::default(),
            scheduled: Vec::new(),
            schedule_limit: self.scheduled_limit.saturating_sub(self.scheduled.len()),
            schedule_overflow: false,
            open: true,
            emitted: 0,
            limit: self.derived_limit.saturating_sub(
                self.derived_count.saturating_sub(1)
                    + self.delivery.iter().filter(|e| e.derived).count(),
            ),
            overflow: false,
        }));
        let ctx = BotContext {
            venue: self.venue.strategy_view(),
            account_state: self.account_state.clone(),
            received_at_ms: entry.received_at_ms,
            time: replay.then(|| self.replay_clock.clone()),
            pending: pending.clone(),
        };
        let mut strategy = self.strategy.take().ok_or(BotRunError::Stopped)?;
        let recorder = self.venue.recorder();
        let input_id = entry.input_id.clone();
        let market_id = entry.market_id;
        let close = ClosePending(pending.clone());
        let event_time_ms = match &entry.event {
            BotEvent::Market(MarketEvent::DepthUpdated { depth, .. }) => {
                Some(depth.last_timestamp())
            }
            BotEvent::Market(MarketEvent::Ticker { ticker, .. }) => ticker.timestamp.as_i64(),
            BotEvent::Market(MarketEvent::Transactions { transactions, .. }) => {
                transactions.last().map(|t| t.executed_at)
            }
            BotEvent::Market(MarketEvent::CircuitBreakInfo { info, .. }) => info.timestamp.as_i64(),
            BotEvent::Market(
                MarketEvent::MarketModeUnavailable { .. }
                | MarketEvent::TradeStreamIncomplete { .. },
            ) => None,
            BotEvent::User(user) => user.event_time_ms(),
            BotEvent::Custom(_) => None,
        };
        let (event_type, pair) = match &entry.event {
            BotEvent::Market(MarketEvent::Ticker { pair, .. }) => {
                ("ticker", Some(crate::telemetry::safe(pair)))
            }
            BotEvent::Market(MarketEvent::Transactions { pair, .. }) => {
                ("transactions", Some(crate::telemetry::safe(pair)))
            }
            BotEvent::Market(MarketEvent::DepthUpdated { pair, .. }) => {
                ("depth", Some(crate::telemetry::safe(pair)))
            }
            BotEvent::Market(MarketEvent::CircuitBreakInfo { pair, .. }) => {
                ("circuit_break_info", Some(crate::telemetry::safe(pair)))
            }
            BotEvent::Market(MarketEvent::TradeStreamIncomplete { pair }) => (
                "trade_stream_incomplete",
                Some(crate::telemetry::safe(pair)),
            ),
            BotEvent::Market(MarketEvent::MarketModeUnavailable { pair }) => (
                "market_mode_unavailable",
                Some(crate::telemetry::safe(pair)),
            ),
            BotEvent::User(user) => (user.event_type(), user.pair().map(crate::telemetry::safe)),
            BotEvent::Custom(_) => ("custom", None),
        };
        let decision_span = tracing::info_span!(
            parent: &entry.source_span,
            "strategy_decision",
            decision_id = crate::telemetry::next_id(), event_type, pair,
            market_event_id = market_id,
            received_at_ms = entry.received_at_ms,
            event_time_ms
        );
        let future = Box::pin(
            async move {
                let _close = close;
                if let Some(r) = recorder {
                    let kind = match &entry.event {
                        BotEvent::Market(_) => "market_event",
                        BotEvent::User(_) => "user_event",
                        BotEvent::Custom(_) => "custom_event",
                    };
                    r.record_lazy(kind, || {
                        serde_json::json!({"id":market_id,"input_id":input_id,"type":event_type,
                        "received_at_ms":ctx.received_at_ms(),"processed_at_ms":ctx.now_ms()})
                    });
                }
                tracing::debug!(event = "strategy_started");
                let started = std::time::Instant::now();
                let result = strategy.handle_event(entry.event, &ctx).await;
                if let Err(error) = &result {
                    tracing::error!(
                        event = "strategy_failed",
                        reason_code = S::error_code(error),
                        error_type = std::any::type_name::<S::Error>(),
                        action = "stop_bot"
                    );
                }
                tracing::debug!(
                    event = "strategy_finished",
                    success = result.is_ok(),
                    elapsed_ms = started.elapsed().as_secs_f64() * 1000.0
                );
                (strategy, result)
            }
            .instrument(decision_span),
        );
        self.active = Some(ActiveHandler {
            future,
            pending,
            input_id: entry.input_id.clone(),
            market_id,
            recovery: entry.recovery,
            replay,
        });
        Ok(())
    }
    fn finish_handler(
        &mut self,
        result: Result<(), S::Error>,
    ) -> Result<(), BotRunError<S::Error>> {
        let active = self.active.take().unwrap();
        let (emitted, scheduled) = {
            let mut p = active.pending.lock().unwrap();
            p.open = false;
            if p.schedule_overflow {
                return Err(BotRunError::ScheduledLimit);
            }
            if p.overflow {
                return Err(BotRunError::DerivedLimit);
            }
            (
                p.queue.drain(..).collect::<Vec<_>>(),
                p.scheduled.drain(..).collect::<Vec<_>>(),
            )
        };
        result.map_err(BotRunError::Strategy)?;
        // FIFO優先のため外部入力を退避する前に、復元後の全件数を検証する。
        self.ensure_delivery_capacity(emitted.len())?;
        // 派生イベントは待機中に受信した市場入力より先にFIFOで配送する。
        let external_start = self
            .delivery
            .iter()
            .position(|e| !e.derived)
            .unwrap_or(self.delivery.len());
        let queued = self.delivery.split_off(external_start);
        let ingestion = emitted.into_iter().try_for_each(|event| {
            self.ingest(
                active.input_id.clone(),
                event,
                active.recovery,
                active.market_id,
                true,
            )
        });
        self.delivery.extend(queued);
        ingestion?;
        for (execute_at_ms, event) in scheduled {
            if self.scheduled.len() >= self.scheduled_limit {
                return Err(BotRunError::ScheduledLimit);
            }
            self.next_scheduled_id = self
                .next_scheduled_id
                .checked_add(1)
                .ok_or(BotRunError::ScheduleIdOverflow)?;
            let info = ScheduledEventInfo {
                id: self.next_scheduled_id,
                scheduled_at_ms: self.last_time.expect("replay schedule"),
                execute_at_ms,
                input_id: active.input_id.clone(),
            };
            if let Some(r) = self.venue.recorder() {
                r.record_lazy("scheduled_event_reserved", || serde_json::json!(&info));
            }
            self.scheduled
                .insert((execute_at_ms, info.id), ScheduledEvent { info, event });
        }
        Ok(())
    }
    /// 評価終了時に戦略Futureを破棄する。送信済みvenue操作は取り消さない。
    pub fn stop_pending_handler(&mut self) {
        self.active.take();
        self.venue.set_replay_waker(None);
        self.venue.set_replay_driver(false);
    }
}

struct Pending<C> {
    scheduled: Vec<(i64, C)>,
    schedule_limit: usize,
    schedule_overflow: bool,
    queue: std::collections::VecDeque<BotEvent<C>>,
    open: bool,
    emitted: usize,
    limit: usize,
    overflow: bool,
}
struct ClosePending<C>(std::sync::Arc<std::sync::Mutex<Pending<C>>>);
impl<C> Drop for ClosePending<C> {
    fn drop(&mut self) {
        if let Ok(mut p) = self.0.lock() {
            p.open = false;
        }
    }
}

impl<E: std::fmt::Debug> std::fmt::Display for BotRunError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl<E: std::fmt::Debug> std::error::Error for BotRunError<E> {}

pub(crate) type TimedBitbankMessage = (i64, String, BitbankInboundMessage, tracing::Span);

fn spawn_simulation_actor<S: BotStrategy<V>, V: TradingVenue>(
    strategy: S,
    venue: V,
    buffer: usize,
    mut raw_rx: mpsc::Receiver<TimedBitbankMessage>,
    input_failed: std::sync::Arc<std::sync::atomic::AtomicU8>,
    account_state_config: crate::account_state::AccountStateConfig,
    auto_sync_pairs: Vec<String>,
) -> BotHandle<S::CustomEvent> {
    let (tx, mut event_rx) = mpsc::channel(buffer);
    let event_tx = BotEventSender {
        tx,
        user_observer: None,
    };
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let run_id = crate::telemetry::next_id();
    let span = tracing::info_span!("bot", run_id, mode = "simulation");
    let handle_span = span.clone();
    let mut runner = BotRunner::new(strategy, venue.clone())
        .with_account_state_config(account_state_config)
        .with_auto_account_sync(auto_sync_pairs);
    let account_state = runner.account_state().clone();
    let join_handle = tokio::spawn(async move {
        let _lifetime = crate::telemetry::TaskLifetime("bot");
        tracing::info!(event = "bot_started", library_version = env!("CARGO_PKG_VERSION"));
        let mut driver = crate::simulation::SimulationDriver::new_realtime_paper(
            venue.simulation_config().unwrap(),
            venue.simulation_time_model(),
        )
        .map_err(|e| {
            tracing::error!(event = "bot_failed", stage = "initialization", reason_code = crate::error_diagnostics::venue(&crate::trading_venue::TradingVenueError::Paper(e.clone())).0, action = "stop_bot");
            format!("{e:?}")
        })?;
        venue.begin_simulation().map_err(|e| {
            tracing::error!(event = "bot_failed", stage = "initialization", reason_code = crate::error_diagnostics::venue(&e).0, action = "stop_bot");
            format!("{e:?}")
        })?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                _ = tick.tick() => {}
            }
            // 時刻を先に採取し、そこで受信済みの入力を全て登録してから進める。
            let through = crate::execution_recording::timestamp_ms() as i64;
            enum Input<C> {
                Raw(String, BitbankInboundMessage, tracing::Span),
                Event(BotEvent<C>, tracing::Span),
            }
            let mut batch = Vec::new();
            while let Ok((time, pair, message, span)) = raw_rx.try_recv() {
                batch.push((time, Input::Raw(pair, message, span)));
            }
            while let Ok((time, event, span)) = event_rx.try_recv() {
                batch.push((time, Input::Event(event, span)));
            }
            batch.sort_by_key(|(time, _)| *time);
            let mut result = Ok(());
            let failures = input_failed.swap(0, std::sync::atomic::Ordering::Relaxed);
            for (flag, reason) in [
                (crate::websocket_handler::INPUT_OVERFLOW, "input_buffer_full"),
                (crate::websocket_handler::INPUT_MALFORMED, "malformed_input"),
                (crate::websocket_handler::INPUT_RECONNECT, "feed_reconnecting"),
                (crate::websocket_handler::INPUT_TERMINATED, "feed_terminated"),
            ] { if failures & flag != 0 { driver.mark_incomplete(reason); } }
            for (received, input) in batch {
                result = match input {
                    Input::Raw(pair, message, span) => {
                        let parent = if span.is_none() { tracing::Span::current() } else { span };
                        let delivery_span = tracing::info_span!(parent: &parent, "bot_delivery", run_id);
                        delivery_span.in_scope(|| driver.admit_bitbank(received, None, pair.clone(), pair, message))
                    }
                    Input::Event(event, span) => {
                        let parent = if span.is_none() { tracing::Span::current() } else { span };
                        let delivery_span = tracing::info_span!(parent: &parent, "bot_delivery", run_id);
                        delivery_span.in_scope(|| driver.admit_event(received, None, event))
                    },
                };
                if result.is_err() {
                    break;
                }
            }
            if result.is_ok() {
                result = driver.advance_to(&mut runner, through, None, &cancel).await;
            }
            if let Err(error) = result {
                runner.venue().mark_market_incomplete(&error);
                runner.record_settlement();
                if let Some(recorder) = runner.venue().recorder() {
                    recorder.record_lazy(
                        "simulation_outcome",
                        || serde_json::json!({"simulation":driver.report(),"error":error}),
                    );
                }
                tracing::error!(event = "bot_failed", stage = "simulation", reason_code = crate::telemetry::simulation_reason(&error), action = "stop_bot");
                return Err(error);
            }
        }
        // 末尾の先読み分や操作期限を強制完了しない。
        let pending_handler = runner.handler_pending();
        runner.stop_pending_handler();
        runner.record_settlement();
        if let Some(recorder) = runner.venue().recorder() {
            recorder.record_lazy(
                "simulation_outcome",
                || serde_json::json!({"simulation":driver.report(),"shutdown":true,
                    "pending_handler":pending_handler,"pending_deliveries":runner.pending_delivery_count(),
                    "pending_scheduled":runner.pending_scheduled(),"final_time_ms":runner.now_ms()}),
            );
        }
        tracing::info!(event = "bot_stopped", requested = true, reason_code = "shutdown_requested", pending_handler, pending_deliveries = runner.pending_delivery_count(), pending_scheduled = runner.pending_scheduled().len());
        Ok(())
    }.instrument(span).with_current_subscriber());
    BotHandle {
        event_tx,
        account_state,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
        span: handle_span,
    }
}

impl<S: BotStrategy<crate::paper_execution::PaperTradingVenue>>
    BotRunner<S, crate::paper_execution::PaperTradingVenue>
{
    pub fn paper_diagnostics(&self) -> Option<crate::paper_execution::PaperDiagnosticSnapshot> {
        self.venue.diagnostics().map(|d| d.snapshot())
    }
}
