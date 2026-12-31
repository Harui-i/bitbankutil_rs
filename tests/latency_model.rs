use bitbankutil_rs::book_units::literal;
use bitbankutil_rs::{
    execution_recording::*,
    market_event::{MarketDepthSnapshot, MarketEvent, MarketTrade},
    order_domain::*,
    paper_execution::*,
    trading_venue::TradingVenue,
};

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<ExecutionRecord>>>);
impl EventSink for Records {
    fn append(&mut self, record: &ExecutionRecord) -> std::io::Result<()> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Records {
    fn records(&self) -> Vec<ExecutionRecord> {
        self.0.lock().unwrap().clone()
    }
}

fn engine(now_ms: i64, delta: i64, recorder: Option<ExecutionRecorder>) -> PaperExecutionEngine {
    let mut config = PaperExecutionConfig::bitbank_spot_default("btc_jpy").unwrap();
    config.time_model = PaperTimeModel::FixedOffset {
        exchange_minus_local_ms: delta,
    };
    config.fee_schedule = PaperFeeSchedule::new(literal("0"), literal("0"));
    let mut engine = PaperExecutionEngine::new(
        config,
        PaperClock::Replay { now_ms },
        [("btc", 10), ("jpy", 1_000_000)]
            .into_iter()
            .map(|(asset, n)| BalanceSnapshot {
                asset: asset.into(),
                free_amount: n.into(),
                locked_amount: 0.into(),
                onhand_amount: n.into(),
            })
            .collect(),
        recorder,
    )
    .unwrap();
    let exchange_ms = now_ms.checked_add(delta).unwrap();
    engine.apply_market_event(&MarketEvent::DepthUpdated {
        pair: "btc_jpy".into(),
        depth: MarketDepthSnapshot::new(
            std::collections::BTreeMap::from([(1_000_000.into(), literal("1.0"))]),
            std::collections::BTreeMap::from([(1.into(), literal("1.0"))]),
            exchange_ms,
        ),
    });
    engine
}

fn sell(price: i32) -> DesiredLimitOrder {
    DesiredLimitOrder::limit("btc_jpy".into(), OrderSide::Sell, 1.into(), price.into())
}

async fn assert_pending<F: Future>(future: &mut Pin<Box<F>>) {
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

async fn poll_once<F: Future>(future: &mut Pin<Box<F>>) {
    std::future::poll_fn(|cx| {
        let _ = future.as_mut().poll(cx);
        std::task::Poll::Ready(())
    })
    .await;
}

fn fast_empty_config() -> PaperLatencyConfig {
    PaperLatencyConfig {
        placement: PaperOperationLatency::fixed(0, 0),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(100),
            response: LatencyDistribution::fixed(500),
            fast_empty: Some(PaperOperationLatency::fixed(10, 20)),
        },
        notification: LatencyDistribution::fixed(0),
        ..Default::default()
    }
}

#[tokio::test]
async fn query_streams_do_not_shift_placement_or_cancellation_delays() {
    async fn run(with_queries: bool) -> (serde_json::Value, serde_json::Value) {
        let records = Records::default();
        let recorder = ExecutionRecorder::new("crn", serde_json::json!({}), records.clone());
        let config = PaperLatencyConfig::bitbank_spot_realistic(777);
        let venue =
            PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), config).unwrap();
        if with_queries {
            let v = venue.clone();
            let mut orders = Box::pin(v.open_orders("btc_jpy"));
            assert_pending(&mut orders).await;
            let v = venue.clone();
            let mut balances = Box::pin(v.balances());
            assert_pending(&mut balances).await;
        }
        let v = venue.clone();
        let mut place = Box::pin(v.place_order(sell(100).into()));
        assert_pending(&mut place).await;
        let v = venue.clone();
        let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(77)]));
        assert_pending(&mut cancel).await;
        let records = records.records();
        let pick = |kind: &str| {
            let record = records
                .iter()
                .find(|r| r.kind == "paper_operation_requested" && r.data["kind"] == kind)
                .unwrap();
            serde_json::json!({
                "entry_delay_ms": record.data["entry_delay_ms"],
                "response_delay_ms": record.data["response_delay_ms"],
                "effective_local_ms": record.data["effective_local_ms"],
                "response_at_ms": record.data["response_at_ms"],
                "worker_collision": record.data["worker_collision"],
            })
        };
        (pick("place"), pick("cancel"))
    }
    let baseline = run(false).await;
    let with_queries = run(true).await;
    assert_eq!(baseline, with_queries);
}

#[tokio::test]
async fn fast_empty_cancel_returns_early_without_account_publication() {
    let records = Records::default();
    let recorder = ExecutionRecorder::new("fast-empty", serde_json::json!({}), records.clone());
    let venue =
        PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), fast_empty_config())
            .unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(1010).unwrap();
    venue.process_internal_events(1029).unwrap();
    std::future::poll_fn(|cx| {
        assert!(cancel.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    venue.process_internal_events(1030).unwrap();
    let result = cancel.await.unwrap();
    assert!(result.orders.is_empty());
    assert_eq!(venue.pending_operations().len(), 0);
    let records = records.records();
    let effective = records
        .iter()
        .find(|r| r.kind == "paper_operation_effective")
        .unwrap();
    assert_eq!(effective.data["local_ms"], 1010);
    assert_eq!(effective.data["fast_empty"], true);
    assert_eq!(effective.data["stalled"], false);
    assert_eq!(effective.data["worker_collision"], false);
    assert!(!records.iter().any(|r| r.kind == "paper_local_state"));
}

#[tokio::test]
async fn fast_empty_cancel_falls_back_for_live_order_and_uses_fast_response_when_it_fills() {
    // 対象注文が生存している場合は本来の到着時刻まで待つ。
    let records = Records::default();
    let recorder = ExecutionRecorder::new("live", serde_json::json!({}), records.clone());
    let venue =
        PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), fast_empty_config())
            .unwrap();
    let id = venue
        .place_order(sell(100).into())
        .await
        .unwrap()
        .order_id
        .unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![id]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(1010).unwrap();
    venue.process_internal_events(1099).unwrap();
    std::future::poll_fn(|cx| {
        assert!(cancel.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    venue.process_internal_events(1100).unwrap();
    venue.process_internal_events(1599).unwrap();
    std::future::poll_fn(|cx| {
        assert!(cancel.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    venue.process_internal_events(1600).unwrap();
    let result = cancel.await.unwrap();
    assert_eq!(result.orders.len(), 1);
    let effective = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_effective")
        .last()
        .unwrap();
    assert_eq!(effective.data["local_ms"], 1100);
    assert_eq!(effective.data["fast_empty"], false);

    // 先のチェック後、本来の到着までに対象が約定した場合は短い応答遅延を使う。
    let second_records = Records::default();
    let second_recorder =
        ExecutionRecorder::new("filled", serde_json::json!({}), second_records.clone());
    let venue = PaperTradingVenue::with_latency(
        engine(1000, 0, Some(second_recorder)),
        fast_empty_config(),
    )
    .unwrap();
    let id = venue
        .place_order(sell(100).into())
        .await
        .unwrap()
        .order_id
        .unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![id]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(1010).unwrap();
    venue.advance_replay_time(1050).unwrap();
    venue
        .on_market_event(&MarketEvent::Transactions {
            pair: "btc_jpy".into(),
            transactions: vec![MarketTrade {
                transaction_id: 1,
                executed_at: 1040,
                side: OrderSide::Buy,
                price: 101.into(),
                amount: literal("1"),
            }],
        })
        .unwrap();
    venue.advance_trade_watermark(1050).unwrap();
    venue.process_internal_events(1100).unwrap();
    venue.process_internal_events(1119).unwrap();
    std::future::poll_fn(|cx| {
        assert!(cancel.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    venue.process_internal_events(1120).unwrap();
    let result = cancel.await.unwrap();
    assert!(result.orders.is_empty());
    let effective = second_records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_effective")
        .last()
        .unwrap();
    assert_eq!(effective.data["local_ms"], 1100);
    assert_eq!(effective.data["fast_empty"], true);
    assert_eq!(effective.data["response_delay_ms"], 20);
}

#[tokio::test]
async fn minute_stall_uses_exchange_clock_and_shares_release_within_minute() {
    let window = MinuteStallWindow {
        start_ms_of_min: 42_450,
        end_ms_of_min: 43_236,
        probability: 1.0,
        release_jitter_std_ms: 0.0,
        max_jitter_ms: 0,
    };
    let records = Records::default();
    let recorder = ExecutionRecorder::new("offset-stall", serde_json::json!({}), records.clone());
    let config = PaperLatencyConfig {
        placement: PaperOperationLatency::fixed(500, 100),
        notification: LatencyDistribution::fixed(0),
        minute_stall: MinuteStallModel::Fixed(window),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(0, 42_000, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut place = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut place).await;
    let pending = v.pending_operations();
    assert_eq!(pending[0]["effective_local_ms"], 1_236);
    assert_eq!(pending[0]["effective_exchange_ms"], 43_236);
    assert_eq!(pending[0]["stalled"], true);
    venue.process_internal_events(1_235).unwrap();
    std::future::poll_fn(|cx| {
        assert!(place.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    venue.process_internal_events(1_236).unwrap();
    venue.process_internal_events(1_336).unwrap();
    place.await.unwrap();
    let effective = records
        .records()
        .into_iter()
        .find(|r| r.kind == "paper_operation_effective")
        .unwrap();
    assert_eq!(effective.data["local_ms"], 1_236);
    assert_eq!(effective.data["stalled"], true);

    // 同じ分の異なる要求は同じ解除時刻を共有する。
    let shared_window = MinuteStallWindow {
        probability: 1.0,
        release_jitter_std_ms: 70.0,
        max_jitter_ms: 250,
        ..window
    };
    let shared_records = Records::default();
    let recorder = ExecutionRecorder::new(
        "shared-stall",
        serde_json::json!({}),
        shared_records.clone(),
    );
    let config = PaperLatencyConfig {
        placement: PaperOperationLatency::fixed(0, 0),
        notification: LatencyDistribution::fixed(0),
        minute_stall: MinuteStallModel::Fixed(shared_window),
        ..Default::default()
    };
    let venue =
        PaperTradingVenue::with_latency(engine(2_450, 40_000, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut first = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut first).await;
    venue.advance_replay_time(2_500).unwrap();
    let v = venue.clone();
    let mut second = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut second).await;
    let pending = v.pending_operations();
    assert_eq!(pending.len(), 2);
    let release = pending[0]["effective_local_ms"].as_i64().unwrap();
    assert_eq!(pending[1]["effective_local_ms"], release);
    assert!(release >= 2_986);
    venue.process_internal_events(release).unwrap();
    let effective: Vec<ExecutionRecord> = shared_records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_effective")
        .collect();
    assert_eq!(effective.len(), 2);
    assert!(effective.iter().all(|r| r.data["local_ms"] == release));
    assert!(effective.iter().all(|r| r.data["stalled"] == true));
    let _ = (first, second);
}

#[tokio::test]
async fn single_worker_serializes_post_operations_with_handover() {
    let records = Records::default();
    let recorder = ExecutionRecorder::new("workers", serde_json::json!({}), records.clone());
    let config = PaperLatencyConfig {
        seed: 123,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(30),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut futures = Vec::new();
    for price in 100..105 {
        let mut future = Box::pin(v.place_order(sell(price).into()));
        assert_pending(&mut future).await;
        futures.push(future);
    }
    let requested: Vec<ExecutionRecord> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_requested" && r.data["kind"] == "place")
        .collect();
    assert_eq!(requested.len(), 5);
    let mut previous_response = None;
    for (index, record) in requested.iter().enumerate() {
        let entry = record.data["effective_local_ms"].as_i64().unwrap();
        let response = record.data["response_at_ms"].as_i64().unwrap();
        if let Some(previous) = previous_response {
            assert_eq!(entry, previous + 30);
        } else {
            assert_eq!(entry, 1010);
            assert_eq!(record.data["worker_collision"], false);
        }
        if index > 0 {
            assert_eq!(record.data["worker_collision"], true);
        }
        assert_eq!(response, entry + 100);
        previous_response = Some(response);
    }
    venue.process_internal_events(2000).unwrap();
    for future in futures {
        future.await.unwrap();
    }
}

#[tokio::test]
async fn eighteen_workers_have_low_collision_rate_and_get_queries_do_not_contend() {
    let records = Records::default();
    let recorder = ExecutionRecorder::new("pool18", serde_json::json!({}), records.clone());
    let config = PaperLatencyConfig {
        seed: 456,
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 18,
            handover: LatencyDistribution::fixed(0),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), config).unwrap();
    for batch in 0..800 {
        let batch_at = 1000 + batch * 500;
        if batch > 0 {
            venue.advance_replay_time(batch_at).unwrap();
        }
        for _ in 0..2 {
            let v = venue.clone();
            let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(1)]));
            poll_once(&mut cancel).await;
        }
        venue.process_internal_events(batch_at + 10).unwrap();
        venue.process_internal_events(batch_at + 110).unwrap();
    }
    let requested: Vec<ExecutionRecord> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_requested" && r.data["kind"] == "cancel")
        .collect();
    assert_eq!(requested.len(), 1600);
    let collisions = requested
        .iter()
        .filter(|r| r.data["worker_collision"] == true)
        .count();
    let fraction = collisions as f64 / requested.len() as f64;
    assert!(
        (0.02..0.10).contains(&fraction),
        "collision fraction {fraction}"
    );

    // GET照会はPOSTワーカーを共有しない。
    let query_records = Records::default();
    let recorder = ExecutionRecorder::new("get", serde_json::json!({}), query_records.clone());
    let config = PaperLatencyConfig {
        placement: PaperOperationLatency::fixed(0, 1000),
        orders_query: PaperOperationLatency::fixed(10, 10),
        balances_query: PaperOperationLatency::fixed(10, 10),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(0),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut place = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut place).await;
    let v = venue.clone();
    let mut orders = Box::pin(v.open_orders("btc_jpy"));
    assert_pending(&mut orders).await;
    venue.process_internal_events(1020).unwrap();
    assert_eq!(orders.await.unwrap().len(), 1);
    std::future::poll_fn(|cx| {
        assert!(place.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let query_requests: Vec<ExecutionRecord> = query_records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_query_requested")
        .collect();
    assert!(
        query_requests
            .iter()
            .all(|r| r.data["worker_collision"] == false)
    );
    venue.process_internal_events(2000).unwrap();
    place.await.unwrap();
}

#[tokio::test]
async fn fast_empty_cancel_shortens_worker_reservation_only_for_latest_operation() {
    let config = PaperLatencyConfig {
        seed: 789,
        placement: PaperOperationLatency::fixed(0, 100),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(100),
            response: LatencyDistribution::fixed(500),
            fast_empty: Some(PaperOperationLatency::fixed(10, 20)),
        },
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(30),
        }),
        ..Default::default()
    };

    // 先行予約が無い場合は、空取消が自分の予約を1030へ前倒しする。
    let solo_records = Records::default();
    let solo_recorder =
        ExecutionRecorder::new("shorten-solo", serde_json::json!({}), solo_records.clone());
    let venue =
        PaperTradingVenue::with_latency(engine(1000, 0, Some(solo_recorder)), config.clone())
            .unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(999)]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(1010).unwrap();
    venue.advance_replay_time(1030).unwrap();
    let v = venue.clone();
    let mut solo_place = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut solo_place).await;
    let requested: Vec<ExecutionRecord> = solo_records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_requested" && r.data["kind"] == "place")
        .collect();
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].data["worker_collision"], false);
    assert_eq!(requested[0].data["effective_local_ms"], 1030);
    let _ = (cancel, solo_place);

    // 先行予約が1100まで残る場合は、1030への前倒しで1100を消さない。
    let records = Records::default();
    let recorder = ExecutionRecorder::new("shorten", serde_json::json!({}), records.clone());
    let venue = PaperTradingVenue::with_latency(engine(1000, 0, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut first_place = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut first_place).await;
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(999)]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(1010).unwrap();
    let pending = venue.pending_operations();
    let cancel_pending = pending
        .iter()
        .find(|operation| operation["kind"] == "cancel")
        .unwrap();
    assert_eq!(cancel_pending["worker_collision"], false);
    assert_eq!(cancel_pending["fast_empty"], true);
    venue.advance_replay_time(1030).unwrap();
    let v = venue.clone();
    let mut second_place = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut second_place).await;
    let requested: Vec<ExecutionRecord> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_requested" && r.data["kind"] == "place")
        .collect();
    assert_eq!(requested.len(), 2);
    assert_eq!(requested[1].data["worker_collision"], true);
    assert_eq!(requested[1].data["effective_local_ms"], 1130);
    let _ = (first_place, cancel, second_place);
}

#[tokio::test]
async fn late_post_execution_extends_worker_reservation_for_new_request() {
    let records = Records::default();
    let recorder = ExecutionRecorder::new("late-post", serde_json::json!({}), records.clone());
    let config = PaperLatencyConfig {
        seed: 11,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(0, 0, Some(recorder)), config).unwrap();
    let v1 = venue.clone();
    let mut first = Box::pin(v1.place_order(sell(100).into()));
    assert_pending(&mut first).await;
    venue.advance_replay_time(50).unwrap();
    venue.process_internal_events(50).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["response_at_ms"], 150);

    venue.advance_replay_time(120).unwrap();
    let v2 = venue.clone();
    let mut second = Box::pin(v2.place_order(sell(101).into()));
    assert_pending(&mut second).await;
    let requested: Vec<ExecutionRecord> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_requested" && r.data["kind"] == "place")
        .collect();
    assert_eq!(requested.len(), 2);
    assert_eq!(requested[1].data["worker_collision"], true);
    assert_eq!(requested[1].data["effective_local_ms"], 170);
    assert_eq!(requested[1].data["response_at_ms"], 270);
    let _ = (first, second);
}

#[tokio::test]
async fn late_post_execution_shifts_queued_and_chained_place_followers() {
    let records = Records::default();
    let recorder =
        ExecutionRecorder::new("late-post-chain", serde_json::json!({}), records.clone());
    let config = PaperLatencyConfig {
        seed: 12,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(0, 0, Some(recorder)), config).unwrap();
    let v = venue.clone();
    let mut first = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut first).await;
    let mut second = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut second).await;
    let mut third = Box::pin(v.place_order(sell(102).into()));
    assert_pending(&mut third).await;

    venue.advance_replay_time(50).unwrap();
    venue.process_internal_events(50).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 3);
    assert_eq!(pending[0]["response_at_ms"], 150);
    assert_eq!(pending[1]["effective_local_ms"], 170);
    assert_eq!(pending[1]["response_at_ms"], 270);
    assert_eq!(pending[2]["effective_local_ms"], 290);
    assert_eq!(pending[2]["response_at_ms"], 390);

    for time in [150, 170, 270, 290] {
        venue.process_internal_events(time).unwrap();
    }
    let effective_times: Vec<i64> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_effective")
        .map(|r| r.data["local_ms"].as_i64().unwrap())
        .collect();
    assert_eq!(effective_times, [50, 170, 290]);
    let _ = (first, second, third);
}

#[tokio::test]
async fn late_cancel_path_shifts_queued_and_chained_followers_with_precheck_fallback() {
    let records = Records::default();
    let recorder =
        ExecutionRecorder::new("late-cancel-chain", serde_json::json!({}), records.clone());
    let mut engine = engine(0, 0, Some(recorder));
    let order_id = engine.place_order(sell(100)).unwrap().order_id.unwrap();
    let config = PaperLatencyConfig {
        seed: 13,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(10),
            response: LatencyDistribution::fixed(100),
            fast_empty: Some(PaperOperationLatency::fixed(5, 20)),
        },
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine, config).unwrap();
    let v = venue.clone();
    let mut first_cancel = Box::pin(v.cancel_orders("btc_jpy", vec![order_id]));
    assert_pending(&mut first_cancel).await;
    let mut second_cancel = Box::pin(v.cancel_orders("btc_jpy", vec![order_id]));
    assert_pending(&mut second_cancel).await;
    let mut follower_place = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut follower_place).await;

    venue.advance_replay_time(50).unwrap();
    venue.process_internal_events(50).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 3);
    assert_eq!(pending[0]["kind"], "cancel");
    assert_eq!(pending[0]["response_at_ms"], 150);
    assert_eq!(pending[1]["kind"], "cancel");
    assert_eq!(pending[1]["effective_local_ms"], 170);
    assert_eq!(pending[1]["response_at_ms"], 270);
    assert_eq!(pending[2]["kind"], "place");
    assert_eq!(pending[2]["effective_local_ms"], 290);
    assert_eq!(pending[2]["response_at_ms"], 390);

    for time in [150, 170, 190, 290] {
        venue.process_internal_events(time).unwrap();
    }
    let effective: Vec<(i64, bool)> = records
        .records()
        .into_iter()
        .filter(|r| r.kind == "paper_operation_effective")
        .map(|r| {
            (
                r.data["local_ms"].as_i64().unwrap(),
                r.data["fast_empty"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(effective, [(50, false), (170, true), (290, false)]);
    let _ = (first_cancel, second_cancel, follower_place);
}

#[tokio::test]
async fn late_response_delivery_extends_worker_reservation_and_shifts_followers() {
    // PlaceResponse が遅れて実行された場合。
    let records = Records::default();
    let recorder = ExecutionRecorder::new(
        "late-place-response",
        serde_json::json!({}),
        records.clone(),
    );
    let config = PaperLatencyConfig {
        seed: 14,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(0, 0, Some(recorder)), config).unwrap();
    let v1 = venue.clone();
    let mut first = Box::pin(v1.place_order(sell(100).into()));
    assert_pending(&mut first).await;
    venue.process_internal_events(10).unwrap();
    let v2 = venue.clone();
    let mut follower = Box::pin(v2.place_order(sell(101).into()));
    assert_pending(&mut follower).await;
    venue.advance_replay_time(140).unwrap();
    venue.process_internal_events(140).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["effective_local_ms"], 160);
    assert_eq!(pending[0]["response_at_ms"], 260);

    let v3 = venue.clone();
    let mut next = Box::pin(v3.place_order(sell(102).into()));
    assert_pending(&mut next).await;
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[1]["worker_collision"], true);
    assert_eq!(pending[1]["effective_local_ms"], 280);
    assert_eq!(pending[1]["response_at_ms"], 380);
    let _ = (first, follower, next);

    // CancelResponse が遅れて実行された場合。
    let records = Records::default();
    let recorder = ExecutionRecorder::new(
        "late-cancel-response",
        serde_json::json!({}),
        records.clone(),
    );
    let config = PaperLatencyConfig {
        seed: 15,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue2 = PaperTradingVenue::with_latency(engine(0, 0, Some(recorder)), config).unwrap();
    let v1 = venue2.clone();
    let mut cancel = Box::pin(v1.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut cancel).await;
    venue2.process_internal_events(10).unwrap();
    let v2 = venue2.clone();
    let mut follower = Box::pin(v2.place_order(sell(100).into()));
    assert_pending(&mut follower).await;
    venue2.advance_replay_time(140).unwrap();
    venue2.process_internal_events(140).unwrap();
    let pending = venue2.pending_operations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["effective_local_ms"], 160);
    assert_eq!(pending[0]["response_at_ms"], 260);

    let v3 = venue2.clone();
    let mut next = Box::pin(v3.place_order(sell(101).into()));
    assert_pending(&mut next).await;
    let pending = venue2.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[1]["worker_collision"], true);
    assert_eq!(pending[1]["effective_local_ms"], 280);
    assert_eq!(pending[1]["response_at_ms"], 380);
    let _ = (cancel, follower, next);
}

#[tokio::test]
async fn fast_empty_precheck_finishing_later_than_reservation_extends_worker() {
    let config = PaperLatencyConfig {
        seed: 16,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(100),
            response: LatencyDistribution::fixed(20),
            fast_empty: Some(PaperOperationLatency::fixed(10, 200)),
        },
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };

    // 新規要求は fast-empty の完了210と引き継ぎ20を待つ。
    let venue = PaperTradingVenue::with_latency(engine(0, 0, None), config.clone()).unwrap();
    let v1 = venue.clone();
    let mut cancel = Box::pin(v1.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut cancel).await;
    venue.process_internal_events(10).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending[0]["response_at_ms"], 210);
    assert_eq!(pending[0]["fast_empty"], true);
    venue.advance_replay_time(120).unwrap();
    let v2 = venue.clone();
    let mut next = Box::pin(v2.place_order(sell(100).into()));
    assert_pending(&mut next).await;
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[1]["worker_collision"], true);
    assert_eq!(pending[1]["effective_local_ms"], 230);
    assert_eq!(pending[1]["response_at_ms"], 330);
    let _ = (cancel, next);

    // 既にキューにいた後続も210+handoverへ移動する。
    let venue = PaperTradingVenue::with_latency(engine(0, 0, None), config).unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut cancel).await;
    let mut follower = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut follower).await;
    venue.process_internal_events(10).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0]["response_at_ms"], 210);
    assert_eq!(pending[1]["effective_local_ms"], 230);
    assert_eq!(pending[1]["response_at_ms"], 330);
    let _ = (cancel, follower);
}

#[tokio::test]
async fn fast_empty_full_cancel_finishing_later_shifts_queued_followers() {
    let mut engine = engine(0, 0, None);
    let order_id = engine.place_order(sell(100)).unwrap().order_id.unwrap();
    let config = PaperLatencyConfig {
        seed: 17,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(100),
            response: LatencyDistribution::fixed(20),
            fast_empty: Some(PaperOperationLatency::fixed(10, 200)),
        },
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine, config).unwrap();
    let v = venue.clone();
    let mut cancel = Box::pin(v.cancel_orders("btc_jpy", vec![order_id]));
    assert_pending(&mut cancel).await;
    let mut follower = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut follower).await;

    // 先のチェックでは注文が残っているため、本来の到着100まで待つ。
    venue.process_internal_events(10).unwrap();
    venue.advance_replay_time(50).unwrap();
    venue
        .on_market_event(&MarketEvent::Transactions {
            pair: "btc_jpy".into(),
            transactions: vec![MarketTrade {
                transaction_id: 1,
                executed_at: 40,
                side: OrderSide::Buy,
                price: 101.into(),
                amount: literal("1"),
            }],
        })
        .unwrap();
    venue.advance_trade_watermark(50).unwrap();
    venue.process_internal_events(100).unwrap();
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0]["kind"], "cancel");
    assert_eq!(pending[0]["response_at_ms"], 300);
    assert_eq!(pending[0]["fast_empty"], true);
    assert_eq!(pending[1]["effective_local_ms"], 320);
    assert_eq!(pending[1]["response_at_ms"], 420);

    venue.advance_replay_time(150).unwrap();
    let v2 = venue.clone();
    let mut next = Box::pin(v2.place_order(sell(102).into()));
    assert_pending(&mut next).await;
    let pending = venue.pending_operations();
    assert_eq!(pending[2]["worker_collision"], true);
    assert_eq!(pending[2]["effective_local_ms"], 440);
    assert_eq!(pending[2]["response_at_ms"], 540);
    let _ = (cancel, follower, next);
}

#[tokio::test]
async fn submit_reconciles_overdue_post_before_worker_acquire_for_place_and_cancel() {
    let config = PaperLatencyConfig {
        seed: 18,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency::fixed(10, 100),
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };

    // place_order
    let venue = PaperTradingVenue::with_latency(engine(0, 0, None), config.clone()).unwrap();
    let v1 = venue.clone();
    let mut first = Box::pin(v1.place_order(sell(100).into()));
    assert_pending(&mut first).await;
    venue.advance_replay_time(120).unwrap();
    let v2 = venue.clone();
    let mut second = Box::pin(v2.place_order(sell(101).into()));
    assert_pending(&mut second).await;
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0]["response_at_ms"], 220);
    assert_eq!(pending[1]["worker_collision"], true);
    assert_eq!(pending[1]["effective_local_ms"], 240);
    assert_eq!(pending[1]["response_at_ms"], 340);
    let _ = (first, second);

    // cancel_orders
    let venue = PaperTradingVenue::with_latency(engine(0, 0, None), config).unwrap();
    let v1 = venue.clone();
    let mut first = Box::pin(v1.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut first).await;
    venue.advance_replay_time(120).unwrap();
    let v2 = venue.clone();
    let mut second = Box::pin(v2.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut second).await;
    let pending = venue.pending_operations();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0]["response_at_ms"], 220);
    assert_eq!(pending[1]["worker_collision"], true);
    assert_eq!(pending[1]["effective_local_ms"], 240);
    assert_eq!(pending[1]["response_at_ms"], 340);
    let _ = (first, second);
}

#[tokio::test]
async fn fast_empty_completion_preserves_worker_dependency_for_later_extension() {
    let config = PaperLatencyConfig {
        seed: 19,
        placement: PaperOperationLatency::fixed(10, 100),
        cancellation: PaperCancellationLatency {
            entry: LatencyDistribution::fixed(10),
            response: LatencyDistribution::fixed(100),
            fast_empty: Some(PaperOperationLatency::fixed(1, 1)),
        },
        notification: LatencyDistribution::fixed(0),
        post_worker_pool: Some(WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(20),
        }),
        ..Default::default()
    };
    let venue = PaperTradingVenue::with_latency(engine(0, 0, None), config).unwrap();
    let v = venue.clone();
    let mut placement_a = Box::pin(v.place_order(sell(100).into()));
    assert_pending(&mut placement_a).await;
    let mut cancellation_b = Box::pin(v.cancel_orders("btc_jpy", vec![OrderId(1)]));
    assert_pending(&mut cancellation_b).await;
    let mut placement_c = Box::pin(v.place_order(sell(101).into()));
    assert_pending(&mut placement_c).await;

    // 空取消Bは1msの先チェック後に2msで早期完了する。
    venue.process_internal_events(1).unwrap();
    venue.process_internal_events(2).unwrap();
    let pending = venue.pending_operations();
    let placement_c_pending = pending
        .iter()
        .find(|operation| operation["kind"] == "place" && operation["effective_local_ms"] == 250)
        .unwrap();
    assert_eq!(placement_c_pending["response_at_ms"], 350);

    // Aの遅延実行で応答が300へ伸び、CはB完了後もAとの依存を保って320へ移動する。
    venue.advance_replay_time(200).unwrap();
    venue.process_internal_events(200).unwrap();
    let pending = venue.pending_operations();
    let placement_a_pending = pending
        .iter()
        .find(|operation| operation["kind"] == "place" && operation["effective_local_ms"] == 10)
        .unwrap();
    assert_eq!(placement_a_pending["response_at_ms"], 300);
    let placement_c_pending = pending
        .iter()
        .find(|operation| operation["kind"] == "place" && operation["response_at_ms"] == 420)
        .unwrap();
    assert_eq!(placement_c_pending["effective_local_ms"], 320);
    assert_eq!(placement_c_pending["response_at_ms"], 420);
    let _ = (placement_a, cancellation_b, placement_c);
}
