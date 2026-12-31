use bitbankutil_rs::{
    bitbank_bot::*,
    book_units::literal,
    event_strategy::*,
    market_event::*,
    order_domain::*,
    paper_execution::*,
    replay::*,
    simulation::SimulationConfig,
    trading_venue::{AccountSnapshot, PlacementRequest, TradingVenue},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::AtomicBool};

type Trace = Arc<Mutex<Vec<Value>>>;
fn log(trace: &Trace, kind: &str, time: i64, value: Value) {
    trace.lock().unwrap().push(json!([kind, time, value]));
}
fn sell() -> DesiredLimitOrder {
    DesiredLimitOrder::limit(
        "btc_jpy".into(),
        OrderSide::Sell,
        literal("1"),
        literal("101"),
    )
}
fn engine(delta: i64) -> PaperExecutionEngine {
    let mut config = PaperExecutionConfig::bitbank_spot_default("btc_jpy").unwrap();
    config.time_model = PaperTimeModel::FixedOffset {
        exchange_minus_local_ms: delta,
    };
    PaperExecutionEngine::new(
        config,
        PaperClock::Replay { now_ms: 0 },
        [("btc", 3), ("jpy", 10000)]
            .into_iter()
            .map(|(asset, n)| BalanceSnapshot {
                asset: asset.into(),
                free_amount: n.into(),
                locked_amount: 0.into(),
                onhand_amount: n.into(),
            })
            .collect(),
        None,
    )
    .unwrap()
}
fn inputs(delta: i64, disconnect: bool) -> PreparedReplay {
    let mut records = vec![
        (
            90,
            "bitbank",
            CapturePayload::Connected {
                endpoint: "fixture".into(),
                subscriptions: vec!["depth".into(), "trades".into()],
            },
        ),
        (
            100,
            "bitbank",
            CapturePayload::Message {
                message: json!(["message",{"room_name":"depth_whole_btc_jpy","message":{"data":{"asks":[["110","10"]],"bids":[["90","10"]],"asks_over":"0","bids_under":"0","asks_under":"0","bids_over":"0","ask_market":"0","bid_market":"0","timestamp":100+delta,"sequenceId":"1"}}}]),
            },
        ),
        (
            105,
            "bybit",
            CapturePayload::Connected {
                endpoint: "fixture".into(),
                subscriptions: vec!["bybit".into()],
            },
        ),
        (
            110,
            "bybit",
            CapturePayload::Message {
                message: json!("start"),
            },
        ),
        (
            155,
            "bitbank",
            CapturePayload::Message {
                message: json!(["message",{"room_name":"transactions_btc_jpy","message":{"data":{"transactions":[{"executed_at":150+delta,"transaction_id":1,"side":"buy","amount":"0.5","price":"101"}]}}}]),
            },
        ),
        (
            170,
            "bitbank",
            CapturePayload::Message {
                message: json!(["message",{"room_name":"depth_diff_btc_jpy","message":{"data":{"a":[["110","9"]],"b":[],"t":165+delta,"s":"2"}}}]),
            },
        ),
    ];
    if disconnect {
        records.push((
            210,
            "bitbank",
            CapturePayload::Disconnected {
                reason: "capture_gap".into(),
            },
        ));
    }
    if disconnect {
        records.push((
            220,
            "bitbank",
            CapturePayload::Connected {
                endpoint: "fixture".into(),
                subscriptions: vec!["depth".into(), "trades".into()],
            },
        ));
    }
    // Each source must cover the full evaluation horizon.
    for exchange in ["bitbank", "bybit"] {
        records.push((
            1000,
            exchange,
            CapturePayload::Message {
                message: json!(["heartbeat"]),
            },
        ));
    }
    let mut sequences = [0_u64; 2];
    PreparedReplay::new(records.into_iter().map(|(time, exchange, payload)| {
        let source = if exchange == "bybit" { 1 } else { 0 };
        sequences[source] += 1;
        Ok((
            if exchange == "bybit" { 1 } else { 0 },
            CaptureRecord {
                format_version: 1,
                exchange: exchange.into(),
                stream: if exchange == "bitbank" {
                    "public"
                } else {
                    "linear"
                }
                .into(),
                session_id: exchange.into(),
                connection_id: if disconnect && exchange == "bitbank" && time >= 220 {
                    "reconnected".into()
                } else {
                    exchange.into()
                },
                sequence: sequences[source],
                received_at_micros: time * 1000,
                payload,
            },
        ))
    }))
    .unwrap()
}
fn market(trace: &Trace, event: &MarketEvent, now: i64) {
    log(
        trace,
        "market",
        now,
        json!(match event {
            MarketEvent::DepthUpdated { .. } => "depth",
            MarketEvent::Transactions { .. } => "trade",
            _ => "other",
        }),
    );
}
struct AsyncStrategy {
    trace: Trace,
    bad_pair: bool,
}
impl BotStrategy<PaperTradingVenue> for AsyncStrategy {
    type CustomEvent = ();
    type Error = String;
    async fn handle_event(
        &mut self,
        event: BotEvent<()>,
        ctx: &BotContext<(), PaperTradingVenue>,
    ) -> Result<(), String> {
        match event {
            BotEvent::Market(e) => market(&self.trace, &e, ctx.now_ms()),
            BotEvent::User(u) => log(&self.trace, "user", ctx.now_ms(), json!(u)),
            BotEvent::Custom(()) => {
                let pair = if self.bad_pair { "bad_jpy" } else { "btc_jpy" };
                let account = ctx.venue().account_snapshot(pair).await;
                log(
                    &self.trace,
                    "account",
                    ctx.now_ms(),
                    result_account(&account),
                );
                if self.bad_pair {
                    return Ok(());
                }
                let placed = ctx
                    .venue()
                    .place_order(PlacementRequest::from(sell()))
                    .await;
                let placed = match placed {
                    Ok(p) => p,
                    Err(e) => {
                        log(
                            &self.trace,
                            "place_error",
                            ctx.now_ms(),
                            json!(format!("{e:?}")),
                        );
                        return Ok(());
                    }
                };
                log(&self.trace, "place", ctx.now_ms(), json!(placed));
                let account = ctx.venue().account_snapshot(pair).await;
                log(
                    &self.trace,
                    "account",
                    ctx.now_ms(),
                    result_account(&account),
                );
                let cancel = ctx
                    .venue()
                    .cancel_orders(pair, vec![placed.order_id.unwrap()])
                    .await;
                log(
                    &self.trace,
                    "cancel",
                    ctx.now_ms(),
                    json!(format!("{cancel:?}")),
                );
                let account = ctx.venue().account_snapshot(pair).await;
                log(
                    &self.trace,
                    "account",
                    ctx.now_ms(),
                    result_account(&account),
                );
            }
        }
        Ok(())
    }
}
fn result_account(
    account: &Result<AccountSnapshot, bitbankutil_rs::trading_venue::TradingVenueError>,
) -> Value {
    match account {
        Ok(a) => json!(a),
        Err(e) => json!(format!("{e:?}")),
    }
}
struct Commands {
    trace: Trace,
    bad_pair: bool,
    stage: u8,
    order: Option<OrderId>,
}
impl EventStrategy for Commands {
    type CustomEvent = ();
    fn on_event(
        &mut self,
        event: StrategyEvent<()>,
        now: i64,
        out: &mut Vec<Request>,
    ) -> Result<bool, String> {
        let pair = if self.bad_pair { "bad_jpy" } else { "btc_jpy" };
        let command = match event {
            StrategyEvent::Input(BotEvent::Market(e)) => {
                market(&self.trace, &e, now);
                return Ok(false);
            }
            StrategyEvent::Input(BotEvent::User(u)) => {
                log(&self.trace, "user", now, json!(u));
                return Ok(false);
            }
            StrategyEvent::Input(BotEvent::Custom(())) => {
                self.stage = 1;
                Command::Account { pair: pair.into() }
            }
            StrategyEvent::Response(r) => {
                match r.value {
                    ResponseValue::Account(a) => {
                        log(&self.trace, "account", now, result_account(&a))
                    }
                    ResponseValue::Placed(p) => {
                        let p = match p {
                            Ok(p) => p,
                            Err(e) => {
                                log(&self.trace, "place_error", now, json!(format!("{e:?}")));
                                return Ok(false);
                            }
                        };
                        self.order = p.order_id;
                        log(&self.trace, "place", now, json!(p));
                    }
                    ResponseValue::Cancelled(c) => {
                        log(&self.trace, "cancel", now, json!(format!("{c:?}")))
                    }
                }
                if self.bad_pair {
                    return Ok(false);
                }
                self.stage += 1;
                match self.stage {
                    2 => Command::Place(sell()),
                    3 | 5 => Command::Account { pair: pair.into() },
                    4 => Command::Cancel {
                        pair: pair.into(),
                        orders: vec![self.order.unwrap()],
                    },
                    _ => return Ok(false),
                }
            }
        };
        out.push(Request {
            id: self.stage as u64,
            command,
        });
        Ok(true)
    }
}

#[tokio::test]
async fn commands_match_async_delivery_query_samples_orders_fills_and_reports() {
    for delta in [0, 25] {
        for delayed in [false, true] {
            for bad_pair in [false, true] {
                for disconnect in [false, true] {
                    let prepared = inputs(delta, disconnect);
                    let config = SimulationConfig { lookahead_ms: 100 };
                    let latency = if delayed {
                        PaperLatencyConfig {
                            placement: PaperOperationLatency::fixed(7, 11),
                            cancellation: PaperCancellationLatency::fixed(13, 17),
                            orders_query: PaperOperationLatency::fixed(3, 5),
                            balances_query: PaperOperationLatency::fixed(9, 19),
                            notification: LatencyDistribution::fixed(23),
                            ..Default::default()
                        }
                    } else {
                        Default::default()
                    };
                    let compiled = prepared
                        .compile(
                            config,
                            PaperTimeModel::FixedOffset {
                                exchange_minus_local_ms: delta,
                            },
                            |r| {
                                Ok(if r.payload.message_is_start() {
                                    Some(())
                                } else {
                                    None
                                })
                            },
                        )
                        .unwrap();
                    for user_events in [false, true] {
                        for end_time_ms in [None, Some(140)] {
                            let expected = Trace::default();
                            let actual = Trace::default();
                            let venue =
                                PaperTradingVenue::with_latency(engine(delta), latency.clone())
                                    .unwrap()
                                    .with_simulation_config(config)
                                    .unwrap();
                            let venue = if user_events {
                                venue.with_user_events()
                            } else {
                                venue
                            };
                            let mut a = BotRunner::new(
                                AsyncStrategy {
                                    trace: expected.clone(),
                                    bad_pair,
                                },
                                venue,
                            );
                            let execution =
                                OwnedPaperExecution::new(engine(delta), latency.clone(), config)
                                    .unwrap();
                            let execution = if user_events {
                                execution.with_user_events()
                            } else {
                                execution
                            };
                            let mut b = EventRunner::new(
                                Commands {
                                    trace: actual.clone(),
                                    bad_pair,
                                    stage: 0,
                                    order: None,
                                },
                                execution,
                            );
                            let options = ReplayOptions {
                                recovery: true,
                                end_time_ms,
                            };
                            let ar = compiled.run(&mut a, options, &AtomicBool::new(false)).await;
                            let br = compiled
                                .run_commands(&mut b, options, &AtomicBool::new(false))
                                .await;
                            assert_eq!(
                                *actual.lock().unwrap(),
                                *expected.lock().unwrap(),
                                "delta={delta} delayed={delayed} bad_pair={bad_pair} gap={disconnect} user_events={user_events} end={end_time_ms:?}"
                            );
                            assert_eq!(
                                serde_json::to_value(br).unwrap(),
                                serde_json::to_value(ar).unwrap()
                            );
                            let diagnostics = a.paper_diagnostics().unwrap();
                            assert_eq!(b.execution().balances(), diagnostics.balances());
                            assert_eq!(b.execution().open_orders(), diagnostics.open_orders());
                        }
                    }
                }
            }
        }
    }
}
trait Start {
    fn message_is_start(&self) -> bool;
}
impl Start for CapturePayload {
    fn message_is_start(&self) -> bool {
        matches!(self,CapturePayload::Message{message} if message=="start")
    }
}

fn realistic_inputs(delta: i64) -> PreparedReplay {
    let mut records: Vec<(i64, usize, CapturePayload)> = vec![
        (
            40,
            1,
            CapturePayload::Connected {
                endpoint: "bybit".into(),
                subscriptions: vec!["bybit".into()],
            },
        ),
        (
            50,
            0,
            CapturePayload::Connected {
                endpoint: "fixture".into(),
                subscriptions: vec!["depth".into(), "trades".into()],
            },
        ),
        (
            100,
            0,
            CapturePayload::Message {
                message: json!(["message",{"room_name":"depth_whole_btc_jpy","message":{"data":{"asks":[["110","10"]],"bids":[["90","10"]],"asks_over":"0","bids_under":"0","asks_under":"0","bids_over":"0","ask_market":"0","bid_market":"0","timestamp":100+delta,"sequenceId":"1"}}}]),
            },
        ),
        (
            800,
            1,
            CapturePayload::Message {
                message: json!("start"),
            },
        ),
        (
            42_400,
            1,
            CapturePayload::Message {
                message: json!("start"),
            },
        ),
    ];
    let mut t = 452;
    let mut diff_seq = 2u64;
    while t < 49_500 {
        let quantity = if diff_seq % 2 == 0 { "9" } else { "10" };
        records.push((
            t,
            0,
            CapturePayload::Message {
                message: json!(["message",{"room_name":"depth_diff_btc_jpy","message":{"data":{"a":[["110",quantity]],"b":[],"t":t+delta,"s":diff_seq.to_string()}}}]),
            },
        ));
        t += 352;
        diff_seq += 1;
    }
    records.push((
        50_000,
        0,
        CapturePayload::Message {
            message: json!(["heartbeat"]),
        },
    ));
    records.push((
        50_000,
        1,
        CapturePayload::Message {
            message: json!(["heartbeat"]),
        },
    ));
    records.sort_by_key(|&(time, source, _)| (time, source));
    let mut sequences = [0u64; 2];
    PreparedReplay::new(records.into_iter().map(|(time, source, payload)| {
        sequences[source] += 1;
        Ok((
            source,
            CaptureRecord {
                format_version: 1,
                exchange: if source == 0 { "bitbank" } else { "bybit" }.into(),
                stream: if source == 0 { "public" } else { "linear" }.into(),
                session_id: if source == 0 { "bitbank" } else { "bybit" }.into(),
                connection_id: if source == 0 { "bitbank" } else { "bybit" }.into(),
                sequence: sequences[source],
                received_at_micros: (time * 1000) as u64,
                payload,
            },
        ))
    }))
    .unwrap()
}

struct RealisticAsync {
    trace: Trace,
}
impl BotStrategy<PaperTradingVenue> for RealisticAsync {
    type CustomEvent = ();
    type Error = String;
    async fn handle_event(
        &mut self,
        event: BotEvent<()>,
        ctx: &BotContext<(), PaperTradingVenue>,
    ) -> Result<(), String> {
        match event {
            BotEvent::Market(e) => market(&self.trace, &e, ctx.now_ms()),
            BotEvent::User(u) => log(&self.trace, "user", ctx.now_ms(), json!(u)),
            BotEvent::Custom(()) => {
                let pair = "btc_jpy";
                let account = ctx.venue().account_snapshot(pair).await;
                log(
                    &self.trace,
                    "account",
                    ctx.now_ms(),
                    result_account(&account),
                );
                let fast = ctx
                    .venue()
                    .cancel_orders(pair, vec![OrderId(999_999)])
                    .await;
                log(
                    &self.trace,
                    "fast_cancel",
                    ctx.now_ms(),
                    json!(format!("{fast:?}")),
                );
                let placed = ctx
                    .venue()
                    .place_order(PlacementRequest::from(sell()))
                    .await;
                let placed = match placed {
                    Ok(p) => {
                        log(&self.trace, "place", ctx.now_ms(), json!(p));
                        p
                    }
                    Err(e) => {
                        log(
                            &self.trace,
                            "place_error",
                            ctx.now_ms(),
                            json!(format!("{e:?}")),
                        );
                        return Ok(());
                    }
                };
                let account = ctx.venue().account_snapshot(pair).await;
                log(
                    &self.trace,
                    "account",
                    ctx.now_ms(),
                    result_account(&account),
                );
                let cancel = ctx
                    .venue()
                    .cancel_orders(pair, vec![placed.order_id.unwrap()])
                    .await;
                log(
                    &self.trace,
                    "cancel",
                    ctx.now_ms(),
                    json!(format!("{cancel:?}")),
                );
            }
        }
        Ok(())
    }
}

struct RealisticSync {
    trace: Trace,
    step: u8,
    order: Option<OrderId>,
    next_id: u64,
}
impl EventStrategy for RealisticSync {
    type CustomEvent = ();
    fn on_event(
        &mut self,
        event: StrategyEvent<()>,
        now: i64,
        out: &mut Vec<Request>,
    ) -> Result<bool, String> {
        let pair = "btc_jpy";
        let mut next = None;
        match event {
            StrategyEvent::Input(BotEvent::Market(e)) => {
                market(&self.trace, &e, now);
                return Ok(false);
            }
            StrategyEvent::Input(BotEvent::User(u)) => {
                log(&self.trace, "user", now, json!(u));
                return Ok(false);
            }
            StrategyEvent::Input(BotEvent::Custom(())) => {
                self.step = 0;
                next = Some(Command::Account { pair: pair.into() });
            }
            StrategyEvent::Response(r) => match r.value {
                ResponseValue::Account(a) => {
                    log(&self.trace, "account", now, result_account(&a));
                    match self.step {
                        0 => {
                            self.step = 1;
                            next = Some(Command::Cancel {
                                pair: pair.into(),
                                orders: vec![OrderId(999_999)],
                            });
                        }
                        3 => {
                            self.step = 4;
                            next = Some(Command::Cancel {
                                pair: pair.into(),
                                orders: vec![self.order.unwrap()],
                            });
                        }
                        _ => {}
                    }
                }
                ResponseValue::Placed(p) if self.step == 2 => match p {
                    Ok(placed) => {
                        log(&self.trace, "place", now, json!(placed));
                        self.order = placed.order_id;
                        self.step = 3;
                        next = Some(Command::Account { pair: pair.into() });
                    }
                    Err(e) => {
                        log(&self.trace, "place_error", now, json!(format!("{e:?}")));
                        return Ok(false);
                    }
                },
                ResponseValue::Cancelled(c) => match self.step {
                    1 => {
                        log(&self.trace, "fast_cancel", now, json!(format!("{c:?}")));
                        self.step = 2;
                        next = Some(Command::Place(sell()));
                    }
                    4 => {
                        log(&self.trace, "cancel", now, json!(format!("{c:?}")));
                        self.step = 5;
                    }
                    _ => {}
                },
                ResponseValue::Placed(_) => {}
            },
        }
        if let Some(command) = next {
            self.next_id += 1;
            out.push(Request {
                id: self.next_id,
                command,
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[tokio::test]
async fn realistic_stochastic_model_parity_covers_stall_fast_empty_and_worker_pool() {
    for delta in [0, 25] {
        for user_events in [false, true] {
            let config = SimulationConfig { lookahead_ms: 100 };
            let latency = PaperLatencyConfig::bitbank_spot_realistic(2026);
            let prepared = realistic_inputs(delta);
            let compiled = prepared
                .compile(
                    config,
                    PaperTimeModel::FixedOffset {
                        exchange_minus_local_ms: delta,
                    },
                    |r| {
                        Ok(if r.payload.message_is_start() {
                            Some(())
                        } else {
                            None
                        })
                    },
                )
                .unwrap();
            let expected = Trace::default();
            let actual = Trace::default();
            let venue = PaperTradingVenue::with_latency(engine(delta), latency.clone())
                .unwrap()
                .with_simulation_config(config)
                .unwrap();
            let venue = if user_events {
                venue.with_user_events()
            } else {
                venue
            };
            let mut async_runner = BotRunner::new(
                RealisticAsync {
                    trace: expected.clone(),
                },
                venue.clone(),
            );
            let execution = OwnedPaperExecution::new(engine(delta), latency, config).unwrap();
            let execution = if user_events {
                execution.with_user_events()
            } else {
                execution
            };
            let mut sync_runner = EventRunner::new(
                RealisticSync {
                    trace: actual.clone(),
                    step: 0,
                    order: None,
                    next_id: 0,
                },
                execution,
            );
            let options = ReplayOptions {
                recovery: true,
                end_time_ms: None,
            };
            let async_report = compiled
                .run(&mut async_runner, options, &AtomicBool::new(false))
                .await;
            let sync_report = compiled
                .run_commands(&mut sync_runner, options, &AtomicBool::new(false))
                .await;
            assert_eq!(
                *actual.lock().unwrap(),
                *expected.lock().unwrap(),
                "delta={delta} user_events={user_events}"
            );
            assert_eq!(
                serde_json::to_value(sync_report).unwrap(),
                serde_json::to_value(async_report).unwrap(),
                "delta={delta} user_events={user_events}"
            );
            let diagnostics = async_runner.paper_diagnostics().unwrap();
            assert_eq!(sync_runner.execution().balances(), diagnostics.balances());
            assert_eq!(
                sync_runner.execution().open_orders(),
                diagnostics.open_orders()
            );
            assert!(
                expected
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| entry[0] == Value::String("fast_cancel".into()))
            );
        }
    }
}
