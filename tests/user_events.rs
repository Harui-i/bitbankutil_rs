mod support;

use bitbankutil_rs::{
    bitbank_bot::*,
    book_units::{Amount, Quantity, literal},
    execution_recording::*,
    market_event::*,
    order_domain::*,
    paper_execution::*,
    replay::*,
    simulation::*,
    trading_venue::{AccountSnapshot, NoTradingVenue, PlacementRequest, TradingVenue},
    user_event::*,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::AtomicBool},
};

fn balance(asset: &str, amount: Amount) -> BalanceSnapshot {
    BalanceSnapshot {
        asset: asset.into(),
        free_amount: amount,
        locked_amount: Amount::ZERO,
        onhand_amount: amount,
    }
}

fn paper_engine(
    pair: &str,
    delta: i64,
    base_initial: Amount,
    jpy_initial: Amount,
    recorder: Option<ExecutionRecorder>,
) -> PaperExecutionEngine {
    let mut config = PaperExecutionConfig::bitbank_spot_default(pair).unwrap();
    config.time_model = PaperTimeModel::FixedOffset {
        exchange_minus_local_ms: delta,
    };
    let base = pair.strip_suffix("_jpy").unwrap();
    PaperExecutionEngine::new(
        config,
        PaperClock::Replay { now_ms: 0 },
        vec![balance(base, base_initial), balance("jpy", jpy_initial)],
        recorder,
    )
    .unwrap()
}

fn depth_record(
    seq: u64,
    received_ms: i64,
    exchange_ms: i64,
    pair: &str,
) -> (usize, CaptureRecord) {
    (
        0,
        CaptureRecord {
            format_version: 1,
            exchange: "bitbank".into(),
            stream: "public".into(),
            session_id: "pub".into(),
            connection_id: "pub-1".into(),
            sequence: seq,
            received_at_micros: (received_ms as u64) * 1000,
            payload: CapturePayload::Message {
                message: json!(["message", {
                    "room_name": format!("depth_whole_{pair}"),
                    "message": {
                        "data": {
                            "asks": [["200", "10"]],
                            "bids": [["100", "10"]],
                            "asks_over": "0",
                            "bids_under": "0",
                            "asks_under": "0",
                            "bids_over": "0",
                            "ask_market": "0",
                            "bid_market": "0",
                            "timestamp": exchange_ms,
                            "sequenceId": seq.to_string()
                        }
                    }
                }]),
            },
        },
    )
}

fn trade_record(
    seq: u64,
    received_ms: i64,
    exchange_ms: i64,
    pair: &str,
    tx_id: i64,
    side: &str,
    price: &str,
    amount: &str,
) -> (usize, CaptureRecord) {
    (
        0,
        CaptureRecord {
            format_version: 1,
            exchange: "bitbank".into(),
            stream: "public".into(),
            session_id: "pub".into(),
            connection_id: "pub-1".into(),
            sequence: seq,
            received_at_micros: (received_ms as u64) * 1000,
            payload: CapturePayload::Message {
                message: json!(["message", {
                    "room_name": format!("transactions_{pair}"),
                    "message": {
                        "data": {
                            "transactions": [{
                                "executed_at": exchange_ms,
                                "transaction_id": tx_id,
                                "side": side,
                                "price": price,
                                "amount": amount
                            }]
                        }
                    }
                }]),
            },
        },
    )
}

fn public_connected(seq: u64, received_ms: i64) -> (usize, CaptureRecord) {
    (
        0,
        CaptureRecord {
            format_version: 1,
            exchange: "bitbank".into(),
            stream: "public".into(),
            session_id: "pub".into(),
            connection_id: "pub-1".into(),
            sequence: seq,
            received_at_micros: (received_ms as u64) * 1000,
            payload: CapturePayload::Connected {
                endpoint: "fixture".into(),
                subscriptions: vec!["depth".into(), "trades".into()],
            },
        },
    )
}

fn public_heartbeat(seq: u64, received_ms: i64) -> (usize, CaptureRecord) {
    (
        0,
        CaptureRecord {
            format_version: 1,
            exchange: "bitbank".into(),
            stream: "public".into(),
            session_id: "pub".into(),
            connection_id: "pub-1".into(),
            sequence: seq,
            received_at_micros: (received_ms as u64) * 1000,
            payload: CapturePayload::Message {
                message: json!(["heartbeat"]),
            },
        },
    )
}

/// live / paper / backtest で共通に動く戦略の例。
/// `TradingVenue` トレイトと `BotEvent::User` だけを使ってローカル注文・残高を追跡する。
struct LocalBookStrategy {
    pair: String,
    placed_ids: Vec<OrderId>,
    stage: u8,
    local_orders: BTreeMap<OrderId, OpenOrder>,
    local_balances: BTreeMap<String, BalanceSnapshot>,
    observed: Arc<Mutex<Vec<(i64, UserEvent)>>>,
    final_snapshot: Arc<Mutex<Option<AccountSnapshot>>>,
}

impl LocalBookStrategy {
    fn new(pair: &str, observed: Arc<Mutex<Vec<(i64, UserEvent)>>>) -> Self {
        Self {
            pair: pair.into(),
            placed_ids: Vec::new(),
            stage: 0,
            local_orders: BTreeMap::new(),
            local_balances: BTreeMap::new(),
            observed,
            final_snapshot: Arc::new(Mutex::new(None)),
        }
    }

    fn apply_user_event(&mut self, event: &UserEvent) {
        match event {
            UserEvent::OrderNew(orders) | UserEvent::OrderUpdated(orders) => {
                for order in orders {
                    if let Some(open) = order.to_open_order() {
                        self.local_orders.insert(open.order_id, open);
                    } else {
                        self.local_orders.remove(&order.order_id);
                    }
                }
            }
            UserEvent::OrderInvalidated(ids) => {
                for id in ids {
                    self.local_orders.remove(id);
                }
            }
            UserEvent::BalanceUpdated(balances) => {
                for balance in balances {
                    self.local_balances
                        .insert(balance.asset.clone(), balance.clone());
                }
            }
            UserEvent::Trade(_) | UserEvent::StreamStatus(_) => {}
        }
    }
}

impl<V: TradingVenue> BotStrategy<V> for LocalBookStrategy {
    type CustomEvent = ();
    type Error = String;

    async fn handle_event(
        &mut self,
        event: BotEvent<Self::CustomEvent>,
        ctx: &BotContext<Self::CustomEvent, V>,
    ) -> Result<(), Self::Error> {
        // 戦略用の view からは内部イベントの取り出し・有効化はできない。
        assert!(ctx.venue().drain_user_events().is_empty());
        assert!(!ctx.venue().user_events_enabled());
        ctx.venue().enable_user_events();
        assert!(!ctx.venue().user_events_enabled());

        match event {
            BotEvent::Market(MarketEvent::DepthUpdated { .. }) if self.stage == 0 => {
                self.stage = 1;
                // 1つの公開約定で2注文を同時に約定させるため、2件の買い指値を入れる。
                for amount in [literal("1"), literal("2")] {
                    let placed = ctx
                        .venue()
                        .place_order(PlacementRequest::from(DesiredLimitOrder::limit(
                            self.pair.clone(),
                            OrderSide::Buy,
                            amount,
                            literal("150"),
                        )))
                        .await
                        .map_err(|e| format!("{e:?}"))?;
                    self.placed_ids.push(placed.order_id.unwrap());
                }
            }
            BotEvent::User(user_event) => {
                self.apply_user_event(&user_event);
                self.observed
                    .lock()
                    .unwrap()
                    .push((ctx.now_ms(), user_event.clone()));
                if let UserEvent::OrderUpdated(orders) = &user_event
                    && orders
                        .iter()
                        .any(|o| o.status == OrderStatus::PartiallyFilled)
                    && self.stage == 1
                {
                    self.stage = 2;
                    let second_id = self.placed_ids[1];
                    ctx.venue()
                        .cancel_orders(&self.pair, vec![second_id])
                        .await
                        .map_err(|e| format!("{e:?}"))?;
                }
            }
            BotEvent::Custom(()) => {
                let snapshot = ctx
                    .venue()
                    .account_snapshot(&self.pair)
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                *self.final_snapshot.lock().unwrap() = Some(snapshot);
            }
            _ => {}
        }
        Ok(())
    }
}

#[tokio::test]
async fn simulated_user_events_track_full_lifecycle_rebate_latency_and_clock_offset() {
    let latency = PaperLatencyConfig {
        placement: PaperOperationLatency {
            entry_ms: 10,
            response_ms: 35,
        },
        cancellation: PaperOperationLatency {
            entry_ms: 15,
            response_ms: 25,
        },
        orders_query: PaperOperationLatency {
            entry_ms: 5,
            response_ms: 5,
        },
        balances_query: PaperOperationLatency {
            entry_ms: 5,
            response_ms: 5,
        },
        notification_ms: 20,
    };
    let config = SimulationConfig { lookahead_ms: 100 };

    let mut baseline: Option<Vec<(i64, UserEvent)>> = None;
    for delta in [-100, 0, 100] {
        // eth_jpy は負の maker 手数料（-0.0002）を検証できる。
        let records = vec![
            public_connected(1, 50),
            depth_record(2, 100, 90 + delta, "eth_jpy"),
            // 200ms で 1.5 ETH 売り約定 -> Order 1 (1 ETH) 全約定 + Order 2 (2 ETH) 0.5 ETH 部分約定。
            trade_record(3, 210, 200 + delta, "eth_jpy", 500, "sell", "150", "1.5"),
            public_heartbeat(4, 900),
        ];
        let prepared = PreparedReplay::new(records.into_iter().map(Ok)).unwrap();
        let compiled = prepared
            .compile(
                config,
                PaperTimeModel::FixedOffset {
                    exchange_minus_local_ms: delta,
                },
                |_| Ok(None::<()>),
            )
            .unwrap();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let strategy = LocalBookStrategy::new("eth_jpy", observed.clone());
        let engine = paper_engine("eth_jpy", delta, literal("0"), literal("1000"), None);
        let venue = PaperTradingVenue::with_latency(engine, latency)
            .unwrap()
            .with_simulation_config(config)
            .unwrap()
            .with_user_events();
        let mut runner = BotRunner::new(strategy, venue.clone());
        let report = compiled
            .run(
                &mut runner,
                ReplayOptions::default(),
                &AtomicBool::new(false),
            )
            .await;
        assert!(report.error.is_none(), "error: {:?}", report.error);
        assert!(!report.incomplete);

        let events = observed.lock().unwrap().clone();
        // OrderNew x2 + BalanceUpdated x2
        // Trade x2 + OrderUpdated x2 + BalanceUpdated x2 (1つの公開約定で2注文約定)
        // Cancel: OrderUpdated(CanceledPartiallyFilled) + BalanceUpdated
        assert_eq!(events.len(), 12, "events={events:#?}");

        // 1つ目の発注: t=100 で要求 -> t=110 で有効化 -> notification_ms=20 -> t=130 で通知準備。
        // ただし戦略は2件目発注 (100+45=145 で開始 -> 190 完了) まで handle_event を抜けないため、
        // 配送時刻自体は handler 完了時の 190ms となる。
        assert!(matches!(
            &events[0].1,
            UserEvent::OrderNew(o) if o[0].order_id == OrderId(1) && o[0].status == OrderStatus::Unfilled
        ));
        assert!(matches!(
            &events[1].1,
            UserEvent::BalanceUpdated(b) if b[0].asset == "jpy" && b[0].locked_amount == literal("150")
        ));
        assert!(matches!(
            &events[2].1,
            UserEvent::OrderNew(o) if o[0].order_id == OrderId(2) && o[0].status == OrderStatus::Unfilled
        ));
        assert!(matches!(
            &events[3].1,
            UserEvent::BalanceUpdated(b) if b[0].asset == "jpy" && b[0].locked_amount == literal("450")
        ));

        // 公開約定は発生時刻 200ms、notification_ms=20 -> 220ms で戦略へ配送。
        // 公開約定の戦略向け配送(210ms)より後、かつ 200+20=220ms で確定通知される。
        assert_eq!(events[4].0, 220);
        let UserEvent::Trade(t1) = &events[4].1 else {
            panic!("expected first trade");
        };
        assert_eq!(t1[0].trade_id, 1);
        assert_eq!(t1[0].order_id, OrderId(1));
        assert_eq!(t1[0].amount, literal("1"));
        assert_eq!(t1[0].price, literal("150"));
        assert_eq!(t1[0].liquidity, TradeLiquidity::Maker);
        // eth_jpy maker rebate = 150 * 1 * -0.0002 = -0.03
        assert_eq!(t1[0].fee_amount_quote, literal("-0.03"));

        let UserEvent::OrderUpdated(u1) = &events[5].1 else {
            panic!("expected FullyFilled order update");
        };
        assert_eq!(u1[0].order_id, OrderId(1));
        assert_eq!(u1[0].status, OrderStatus::FullyFilled);
        assert_eq!(u1[0].remaining_amount, Some(Quantity::ZERO));
        assert_eq!(u1[0].executed_amount, literal("1"));
        assert!(!u1[0].user_cancelable);
        assert_eq!(u1[0].to_open_order(), None);

        let UserEvent::Trade(t2) = &events[7].1 else {
            panic!("expected second trade");
        };
        // 同一公開約定からの2件目の約定でも trade_id は一意に単調増加する。
        assert_eq!(t2[0].trade_id, 2);
        assert_eq!(t2[0].order_id, OrderId(2));
        assert_eq!(t2[0].amount, literal("0.5"));
        assert_eq!(t2[0].fee_amount_quote, literal("-0.015"));

        let UserEvent::OrderUpdated(u2) = &events[8].1 else {
            panic!("expected PartiallyFilled order update");
        };
        assert_eq!(u2[0].order_id, OrderId(2));
        assert_eq!(u2[0].status, OrderStatus::PartiallyFilled);
        assert_eq!(u2[0].remaining_amount, Some(literal("1.5")));
        assert_eq!(u2[0].executed_amount, literal("0.5"));
        assert!(u2[0].user_cancelable);
        assert_eq!(
            u2[0].to_open_order().unwrap().remaining_amount,
            literal("1.5")
        );

        // 220ms で Order 2 を取消要求 -> entry_ms=15 -> 235ms で有効化・確定 ->
        // notification_ms=20 -> 255ms で通知、ただし cancel response は 235+25=260ms なので 260ms で配送。
        assert_eq!(events[10].0, 260);
        let UserEvent::OrderUpdated(u_cancel) = &events[10].1 else {
            panic!("expected CanceledPartiallyFilled order update");
        };
        assert_eq!(u_cancel[0].order_id, OrderId(2));
        assert_eq!(u_cancel[0].status, OrderStatus::CanceledPartiallyFilled);
        assert_eq!(u_cancel[0].remaining_amount, Some(literal("1.5")));
        assert_eq!(u_cancel[0].executed_amount, literal("0.5"));
        assert_eq!(u_cancel[0].average_price, literal("150"));
        assert_eq!(u_cancel[0].canceled_at, Some(235 + delta));
        assert!(!u_cancel[0].user_cancelable);

        // 最終残高は known_account_snapshot() とも一致する。
        let UserEvent::BalanceUpdated(final_jpy) = &events[11].1 else {
            panic!("expected final jpy balance update");
        };
        assert_eq!(final_jpy[0].asset, "jpy");
        assert_eq!(final_jpy[0].locked_amount, Amount::ZERO);
        // 1000 - (150 * 1.5) + 0.03 + 0.015 = 775.045
        assert_eq!(final_jpy[0].free_amount, literal("775.045"));
        let known = venue.known_account_snapshot();
        assert!(known.open_orders.is_empty());
        assert_eq!(
            known
                .balances
                .iter()
                .find(|b| b.asset == "jpy")
                .unwrap()
                .free_amount,
            literal("775.045")
        );

        // 時計差 delta を差し引いたイベント列は完全に一致する。
        let normalized: Vec<_> = events
            .into_iter()
            .map(|(t, ev)| {
                let ev = match ev {
                    UserEvent::OrderNew(mut os) => {
                        for o in &mut os {
                            o.ordered_at -= delta;
                        }
                        UserEvent::OrderNew(os)
                    }
                    UserEvent::OrderUpdated(mut os) => {
                        for o in &mut os {
                            o.ordered_at -= delta;
                            if let Some(v) = &mut o.executed_at {
                                *v -= delta;
                            }
                            if let Some(v) = &mut o.canceled_at {
                                *v -= delta;
                            }
                        }
                        UserEvent::OrderUpdated(os)
                    }
                    UserEvent::Trade(mut ts) => {
                        for tr in &mut ts {
                            tr.executed_at -= delta;
                        }
                        UserEvent::Trade(ts)
                    }
                    other => other,
                };
                (t, ev)
            })
            .collect();
        if let Some(expected) = &baseline {
            assert_eq!(&normalized, expected);
        } else {
            baseline = Some(normalized);
        }
    }
}

#[tokio::test]
async fn end_time_before_user_notification_leaves_pending_operation_and_marks_incomplete() {
    let latency = PaperLatencyConfig {
        notification_ms: 50,
        ..Default::default()
    };
    let config = SimulationConfig { lookahead_ms: 100 };
    let records = vec![
        public_connected(1, 50),
        depth_record(2, 100, 90, "btc_jpy"),
        trade_record(3, 160, 150, "btc_jpy", 1, "sell", "150", "1"),
        public_heartbeat(4, 500),
    ];
    let prepared = PreparedReplay::new(records.into_iter().map(Ok)).unwrap();
    let compiled = prepared
        .compile(config, PaperTimeModel::default(), |_| Ok(None::<()>))
        .unwrap();

    struct PlaceOnce(Arc<Mutex<Vec<(i64, UserEvent)>>>, bool);
    impl BotStrategy<PaperTradingVenue> for PlaceOnce {
        type CustomEvent = ();
        type Error = String;
        async fn handle_event(
            &mut self,
            event: BotEvent<()>,
            ctx: &BotContext<(), PaperTradingVenue>,
        ) -> Result<(), String> {
            match event {
                BotEvent::Market(MarketEvent::DepthUpdated { .. }) if !self.1 => {
                    self.1 = true;
                    ctx.venue()
                        .place_order(PlacementRequest::from(DesiredLimitOrder::limit(
                            "btc_jpy".into(),
                            OrderSide::Buy,
                            literal("1"),
                            literal("150"),
                        )))
                        .await
                        .unwrap();
                }
                BotEvent::User(u) => self.0.lock().unwrap().push((ctx.now_ms(), u)),
                _ => {}
            }
            Ok(())
        }
    }

    let observed = Arc::new(Mutex::new(Vec::new()));
    let engine = paper_engine("btc_jpy", 0, literal("0"), literal("1000"), None);
    let venue = PaperTradingVenue::with_latency(engine, latency)
        .unwrap()
        .with_simulation_config(config)
        .unwrap()
        .with_user_events();
    let mut runner = BotRunner::new(PlaceOnce(observed.clone(), false), venue);
    // 約定は 150ms、notification_ms=50 なので約定通知は 200ms 予定。180ms で打ち切る。
    let report = compiled
        .run(
            &mut runner,
            ReplayOptions {
                recovery: false,
                end_time_ms: Some(180),
            },
            &AtomicBool::new(false),
        )
        .await;
    assert_eq!(report.end_reason, ReplayEndReason::EndTime);
    assert!(report.incomplete);
    let settlement = report.settlement.unwrap();
    assert!(settlement.unsettled);
    assert!(settlement.pending_operations > 0);
    // 100ms 発注の OrderNew + BalanceUpdated (150ms 到着) は配送済みだが、150ms 約定の通知 (200ms 予定) は未配送。
    let events = observed.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, 150);
    assert!(matches!(events[0].1, UserEvent::OrderNew(_)));
    assert!(matches!(events[1].1, UserEvent::BalanceUpdated(_)));
}

#[tokio::test]
async fn bot_builder_with_user_events_enables_simulated_paper_delivery() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    struct PaperLiveLikeStrategy {
        placed: bool,
        observed: Arc<Mutex<Vec<UserEvent>>>,
        done: Option<tokio::sync::oneshot::Sender<()>>,
    }
    impl<V: TradingVenue> BotStrategy<V> for PaperLiveLikeStrategy {
        type CustomEvent = ();
        type Error = String;
        async fn handle_event(
            &mut self,
            event: BotEvent<()>,
            ctx: &BotContext<(), V>,
        ) -> Result<(), String> {
            match event {
                BotEvent::Market(MarketEvent::DepthUpdated { .. }) if !self.placed => {
                    self.placed = true;
                    ctx.venue()
                        .place_order(PlacementRequest::from(DesiredLimitOrder::limit(
                            "btc_jpy".into(),
                            OrderSide::Buy,
                            literal("1"),
                            literal("150"),
                        )))
                        .await
                        .map_err(|e| format!("{e:?}"))?;
                }
                BotEvent::User(u) => {
                    let mut guard = self.observed.lock().unwrap();
                    guard.push(u);
                    if guard.len() >= 2
                        && let Some(tx) = self.done.take()
                    {
                        let _ = tx.send(());
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    let engine = paper_engine("btc_jpy", 0, literal("0"), literal("1000"), None);
    let venue = PaperTradingVenue::new(engine)
        .with_simulation_config(SimulationConfig { lookahead_ms: 20 })
        .unwrap();
    // PaperTradingVenue 側で with_user_events() を呼ばず、BitbankBotBuilder::with_user_events() だけで有効化できる。
    let runtime = BitbankBotBuilder::new(
        PaperLiveLikeStrategy {
            placed: false,
            observed: observed.clone(),
            done: Some(done_tx),
        },
        venue,
    )
    .with_user_events()
    .spawn();

    let now = bitbankutil_rs::execution_recording::timestamp_ms() as i64;
    runtime
        .event_sender()
        .send_at(
            now - 50,
            BotEvent::Market(MarketEvent::DepthUpdated {
                pair: "btc_jpy".into(),
                depth: MarketDepthSnapshot::new(
                    [(literal("200"), literal("5"))].into(),
                    [(literal("100"), literal("5"))].into(),
                    now - 55,
                ),
            }),
        )
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(3), done_rx)
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await.unwrap();

    let events = observed.lock().unwrap();
    assert!(matches!(events[0], UserEvent::OrderNew(_)));
    assert!(matches!(events[1], UserEvent::BalanceUpdated(_)));
}

#[tokio::test]
async fn bitbank_private_capture_replays_across_compiled_streaming_disk_and_capture_paths() {
    fn private_rec(
        seq: u64,
        received_ms: i64,
        conn: &str,
        payload: CapturePayload,
    ) -> (usize, CaptureRecord) {
        (
            1,
            CaptureRecord {
                format_version: 1,
                exchange: "bitbank".into(),
                stream: "private".into(),
                session_id: "priv".into(),
                connection_id: conn.into(),
                sequence: seq,
                received_at_micros: (received_ms as u64) * 1000,
                payload,
            },
        )
    }

    let records = vec![
        public_connected(1, 50),
        private_rec(
            1,
            60,
            "priv-1",
            CapturePayload::Connected {
                endpoint: "pubnub".into(),
                subscriptions: vec!["private".into()],
            },
        ),
        depth_record(2, 100, 95, "btc_jpy"),
        private_rec(
            2,
            110,
            "priv-1",
            CapturePayload::Message {
                message: json!({
                    "method": "spot_order_new",
                    "params": [{
                        "order_id": 11,
                        "pair": "btc_jpy",
                        "side": "buy",
                        "type": "limit",
                        "start_amount": "0.1",
                        "remaining_amount": "0.1",
                        "executed_amount": "0",
                        "price": "100",
                        "average_price": "0",
                        "post_only": true,
                        "user_cancelable": true,
                        "status": "UNFILLED",
                        "ordered_at": 105
                    }]
                }),
            },
        ),
        // 非spot通知は無視されエラーにしない。
        private_rec(
            3,
            115,
            "priv-1",
            CapturePayload::Message {
                message: json!({
                    "method": "margin_payable_update",
                    "params": [{"amount": "10"}]
                }),
            },
        ),
        private_rec(
            4,
            120,
            "priv-1",
            CapturePayload::Message {
                message: json!({
                    "method": "spot_trade",
                    "params": [{
                        "trade_id": 99,
                        "order_id": 11,
                        "pair": "btc_jpy",
                        "side": "buy",
                        "type": "limit",
                        "amount": "0.1",
                        "price": "100",
                        "maker_taker": "maker",
                        "fee_amount_base": "0",
                        "fee_amount_quote": "0",
                        "fee_occurred_amount_quote": "0",
                        "executed_at": 118
                    }]
                }),
            },
        ),
        private_rec(
            5,
            130,
            "priv-1",
            CapturePayload::Disconnected {
                reason: "transport_closed".into(),
            },
        ),
        private_rec(
            6,
            140,
            "priv-2",
            CapturePayload::Connected {
                endpoint: "pubnub".into(),
                subscriptions: vec!["private".into()],
            },
        ),
        private_rec(
            7,
            150,
            "priv-2",
            CapturePayload::Message {
                message: json!({
                    "method": "asset_update",
                    "params": [{
                        "asset": "btc",
                        "amountPrecision": 8,
                        "freeAmount": "0.1",
                        "lockedAmount": "0",
                        "onhandAmount": "0.1",
                        "withdrawingAmount": "0"
                    }]
                }),
            },
        ),
        public_heartbeat(3, 500),
        private_rec(
            8,
            500,
            "priv-2",
            CapturePayload::Message {
                message: json!(["heartbeat"]),
            },
        ),
    ];

    struct RecorderStrategy(Arc<Mutex<Vec<(i64, Value)>>>);
    impl<V: TradingVenue> BotStrategy<V> for RecorderStrategy {
        type CustomEvent = ();
        type Error = String;
        async fn handle_event(
            &mut self,
            event: BotEvent<()>,
            ctx: &BotContext<(), V>,
        ) -> Result<(), String> {
            match event {
                BotEvent::User(u) => self.0.lock().unwrap().push((ctx.now_ms(), json!(u))),
                BotEvent::Market(MarketEvent::DepthUpdated { .. }) => {
                    self.0.lock().unwrap().push((ctx.now_ms(), json!("depth")));
                }
                _ => {}
            }
            Ok(())
        }
    }

    let config = SimulationConfig { lookahead_ms: 50 };
    let options = ReplayOptions {
        recovery: true,
        end_time_ms: None,
    };

    // 1. PreparedReplay / CompiledReplay
    let prepared = PreparedReplay::new(records.clone().into_iter().map(Ok)).unwrap();
    let compiled = prepared
        .compile(config, PaperTimeModel::default(), |_| Ok(None::<()>))
        .unwrap();
    let trace_compiled = Arc::new(Mutex::new(Vec::new()));
    let venue1 = PaperTradingVenue::new(paper_engine(
        "btc_jpy",
        0,
        literal("0"),
        literal("1000"),
        None,
    ))
    .with_simulation_config(config)
    .unwrap();
    let mut r1 = BotRunner::new(RecorderStrategy(trace_compiled.clone()), venue1);
    let rep1 = compiled
        .run(&mut r1, options, &AtomicBool::new(false))
        .await;
    assert!(rep1.error.is_none());
    assert_eq!(rep1.gaps.len(), 1);
    assert!(rep1.gaps[0].end.is_some());
    assert!(rep1.incomplete);

    // 2. Streaming run_replay (BlockCompiler)
    let metadata = StreamingReplayMetadata::scan(records.clone().into_iter().map(Ok)).unwrap();
    let trace_streaming = Arc::new(Mutex::new(Vec::new()));
    let venue2 = PaperTradingVenue::new(paper_engine(
        "btc_jpy",
        0,
        literal("0"),
        literal("1000"),
        None,
    ))
    .with_simulation_config(config)
    .unwrap();
    let mut r2 = BotRunner::new(RecorderStrategy(trace_streaming.clone()), venue2);
    let rep2 = run_replay_with_options(
        &mut r2,
        records.clone().into_iter().map(Ok),
        &metadata,
        options,
        &AtomicBool::new(false),
        |_| Ok(None::<()>),
    )
    .await;
    assert!(rep2.error.is_none());
    assert_eq!(
        *trace_streaming.lock().unwrap(),
        *trace_compiled.lock().unwrap()
    );

    // 3. Disk-backed CompiledBlockReader
    let cache_path = std::env::temp_dir().join(format!(
        "bitbankutil_private_blocks_{}.bbc",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&cache_path);
    let compiler = BlockCompiler::new(
        records.clone().into_iter().map(Ok),
        config,
        PaperTimeModel::default(),
        |_| Ok(None::<()>),
        BlockOptions::default(),
    )
    .unwrap();
    write_compiled_blocks(&cache_path, "private-test-v1", compiler).unwrap();
    let reader = CompiledBlockReader::<()>::open(&cache_path, "private-test-v1").unwrap();
    let trace_disk = Arc::new(Mutex::new(Vec::new()));
    let venue3 = PaperTradingVenue::new(paper_engine(
        "btc_jpy",
        0,
        literal("0"),
        literal("1000"),
        None,
    ))
    .with_simulation_config(config)
    .unwrap();
    let mut r3 = BotRunner::new(RecorderStrategy(trace_disk.clone()), venue3);
    let rep3 =
        run_compiled_block_source(&mut r3, reader, &metadata, options, &AtomicBool::new(false))
            .await;
    let _ = std::fs::remove_file(&cache_path);
    assert!(rep3.error.is_none());
    assert_eq!(*trace_disk.lock().unwrap(), *trace_compiled.lock().unwrap());

    // 4. Non-simulation run_capture_replay
    let trace_capture = Arc::new(Mutex::new(Vec::new()));
    let mut r4 = BotRunner::new(RecorderStrategy(trace_capture.clone()), NoTradingVenue);
    let rep4 = run_capture_replay(
        &mut r4,
        records.clone().into_iter().map(Ok),
        true,
        &AtomicBool::new(false),
        |_| Ok(None::<()>),
    )
    .await;
    assert!(rep4.error.is_none());
    assert_eq!(
        *trace_capture.lock().unwrap(),
        *trace_compiled.lock().unwrap()
    );

    // recovery = false の場合は切断で停止する。
    let venue5 = PaperTradingVenue::new(paper_engine(
        "btc_jpy",
        0,
        literal("0"),
        literal("1000"),
        None,
    ))
    .with_simulation_config(config)
    .unwrap();
    let trace_stop = Arc::new(Mutex::new(Vec::new()));
    let mut r5 = BotRunner::new(RecorderStrategy(trace_stop.clone()), venue5);
    let rep5 = compiled
        .run(
            &mut r5,
            ReplayOptions {
                recovery: false,
                end_time_ms: None,
            },
            &AtomicBool::new(false),
        )
        .await;
    assert_eq!(rep5.end_reason, ReplayEndReason::Disconnected);
    assert!(rep5.incomplete);

    let events = trace_compiled.lock().unwrap();
    assert_eq!(events.len(), 7);
    assert_eq!(
        events[0],
        (
            60,
            json!(UserEvent::StreamStatus(UserStreamStatus::Connected))
        )
    );
    assert_eq!(events[1], (100, json!("depth")));
    assert_eq!(events[2].0, 110);
    assert!(events[2].1.get("OrderNew").is_some());
    assert_eq!(events[3].0, 120);
    assert!(events[3].1.get("Trade").is_some());
    assert_eq!(
        events[4],
        (
            130,
            json!(UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                reason: UserStreamResyncReason::CaptureGap
            }))
        )
    );
    assert_eq!(
        events[5],
        (
            140,
            json!(UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                reason: UserStreamResyncReason::CaptureGap
            }))
        )
    );
    assert_eq!(events[6].0, 150);
    assert!(events[6].1.get("BalanceUpdated").is_some());
}

#[test]
fn decode_bitbank_private_rejects_malformed_object_without_leaking_values() {
    let err = decode_bitbank_private(&json!({
        "method": "spot_order",
        "params": [{
            "order_id": 1,
            "pair": "btc_jpy",
            "side": "buy",
            "type": "limit",
            "executed_amount": "0",
            "average_price": "0",
            "user_cancelable": true,
            "status": "SECRET_SENTINEL_VALUE",
            "ordered_at": 1
        }]
    }))
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(!err.to_string().contains("SECRET_SENTINEL_VALUE"));
}
