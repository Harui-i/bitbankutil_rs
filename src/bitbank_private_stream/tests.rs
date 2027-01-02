use super::*;
use crate::bitbank_private::http_tests::serve;
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
};

#[test]
fn decodes_all_documented_methods() {
    fn decode(method: &str, params: Value) -> BitbankPrivateEvent {
        serde_json::from_value(json!({"method": method, "params": params})).unwrap()
    }

    use BitbankPrivateEvent::*;
    for params in [
        json!([{
            "asset": "btc", "amountPrecision": 8, "freeAmount": "1.25",
            "lockedAmount": "0.25", "onhandAmount": "1.50", "withdrawingAmount": "0"
        }]),
        json!([{
            "asset": "btc", "amount_precision": 8, "free_amount": "1.25",
            "locked_amount": "0.25", "onhand_amount": "1.50", "withdrawing_amount": "0"
        }]),
    ] {
        assert!(matches!(
            decode("asset_update", params),
            AssetUpdate(items) if items[0].amount_precision == 8 && items[0].free_amount == "1.25"
        ));
    }

    let mut order = json!([{
        "order_id": 42, "pair": "btc_jpy", "side": "buy", "type": "stop",
        "start_amount": "0.1", "remaining_amount": null, "executed_amount": "0.1",
        "price": null, "trigger_price": "100", "average_price": "99", "status": "FULLY_FILLED",
        "ordered_at": 1, "executed_at": 3, "triggered_at": 2, "expire_at": null,
        "is_just_triggered": true, "user_cancelable": false
    }]);
    assert!(matches!(
        decode("spot_order_new", order.clone()),
        SpotOrderNew(items) if items[0].is_just_triggered == Some(true)
    ));
    order[0]
        .as_object_mut()
        .unwrap()
        .remove("is_just_triggered");
    assert!(matches!(
        decode("spot_order", order),
        SpotOrder(items) if items[0].executed_at.as_ref().and_then(serde_json::Number::as_u64) == Some(3)
            && items[0].is_just_triggered.is_none()
    ));
    assert!(matches!(
        decode("spot_order_invalidation", json!({"order_id": [1, 2, 3]})),
        SpotOrderInvalidation(update) if update.order_id.len() == 3
    ));

    let trade = decode(
        "spot_trade",
        json!([{
            "order_id": 42, "trade_id": 100, "pair": "btc_jpy", "side": "buy", "type": "stop",
            "amount": "0.1", "price": "99", "maker_taker": "taker", "executed_at": 3,
            "fee_amount_base": "0", "fee_amount_quote": "1", "fee_occurred_amount_quote": "1"
        }]),
    );
    assert!(matches!(trade, SpotTrade(items) if items[0].fee_occurred_amount_quote == "1"));

    for id in [json!(42), json!("42")] {
        let dealer_order = decode(
            "dealer_order_new",
            json!([{
                "order_id": id, "asset": "btc", "side": "buy",
                "price": "99", "amount": "1", "ordered_at": 1
            }]),
        );
        assert!(matches!(dealer_order, DealerOrderNew(items) if items[0].order_id == "42"));
    }

    let withdrawal = decode(
        "withdrawal",
        json!([
            {
                "uuid": "fiat-id", "asset": "jpy", "account_uuid": "bank-id", "amount": "900",
                "fee": "100", "bank_name": "bank", "branch_name": "branch",
                "account_type": "ordinary", "account_number": "1234567", "account_owner": "owner",
                "status": "DONE", "requested_at": 1
            },
            {
                "uuid": "crypto-id", "asset": "btc", "account_uuid": "wallet-id", "amount": "1",
                "fee": "0.0006", "network": "bitcoin", "label": "wallet", "address": "sample",
                "txid": null, "status": "SENDING", "requested_at": 2
            }
        ]),
    );
    assert!(matches!(
        withdrawal,
        Withdrawal(items) if items[0].bank_name.as_deref() == Some("bank") && items[1].txid.is_none()
    ));

    for amount in [
        serde_json::from_str("0.12345678901234567890").unwrap(),
        json!("0.12345678901234567890"),
    ] {
        let deposit = decode(
            "deposit",
            json!([{
                "uuid": "crypto-id", "asset": "btc", "amount": amount, "network": "bitcoin",
                "address": "sample", "txid": null, "found_at": 1, "status": "FOUND"
            }]),
        );
        assert!(matches!(
            deposit,
            Deposit(items) if items[0].amount == "0.12345678901234567890" && items[0].confirmed_at.is_none()
        ));
    }

    assert!(matches!(
        decode(
            "margin_position_update",
            json!([{
                "pair": "btc_jpy", "position_side": "long", "average_price": "99", "open_amount": "1",
                "locked_amount": "0", "product": "99", "unrealized_fee_amount": "1",
                "unrealized_interest_amount": "0"
            }]),
        ),
        MarginPositionUpdate(items) if items[0].position_side == "long"
    ));
    assert!(matches!(
        decode("margin_payable_update", json!([{"amount": "100"}])),
        MarginPayableUpdate(items) if items[0].amount == "100"
    ));
    assert!(matches!(
        decode(
            "margin_notice_update",
            json!([{"what": null, "occurred_at": null, "amount": null, "due_date_at": null}]),
        ),
        MarginNoticeUpdate(items) if items[0].what.is_none()
    ));
}

const AUTH_FIRST: &str =
    r#"{"success":1,"data":{"pubnub_channel":"channel-a","pubnub_token":"initial&token"}}"#;
const AUTH_REFRESH_SAME: &str =
    r#"{"success":1,"data":{"pubnub_channel":"channel-a","pubnub_token":"refreshed-token"}}"#;
const AUTH_REFRESH_NEW: &str =
    r#"{"success":1,"data":{"pubnub_channel":"channel-b","pubnub_token":"refreshed-token"}}"#;

#[derive(Clone, Copy)]
struct ExpectedSubscribe {
    channel: &'static str,
    auth: &'static str,
    tt: &'static str,
    tr: Option<&'static str>,
}

type SubscribeResponseScript = Option<(u16, &'static str)>;

fn spawn_pubnub_script(
    script: Vec<(ExpectedSubscribe, SubscribeResponseScript)>,
) -> (Url, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = std::thread::spawn(move || {
        for (expected, response) in script {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut parts = line.split_whitespace();
            assert_eq!(parts.next(), Some("GET"));
            let url = Url::parse(&format!("http://example.test{}", parts.next().unwrap())).unwrap();
            let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
            let mut mismatches = Vec::new();
            let expected_path = format!("/v2/subscribe/{SUBSCRIBE_KEY}/{}/0", expected.channel);
            if url.path() != expected_path {
                mismatches.push(format!("path {} != {expected_path}", url.path()));
            }
            if query.get("uuid").map(|value| value.as_ref()) != Some(expected.channel) {
                mismatches.push(format!("uuid != {}", expected.channel));
            }
            if query.get("auth").map(|value| value.as_ref()) != Some(expected.auth) {
                mismatches.push(format!("auth != {}", expected.auth));
            }
            if query.get("tt").map(|value| value.as_ref()) != Some(expected.tt) {
                mismatches.push(format!("tt != {}", expected.tt));
            }
            if query.get("tr").map(|value| value.as_ref()) != expected.tr {
                mismatches.push(format!("tr != {:?}", expected.tr));
            }
            for line in reader.by_ref().lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            if !mismatches.is_empty() {
                let body = mismatches.join("; ");
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                panic!("unexpected PubNub request: {body}");
            }
            if let Some((status, body)) = response {
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        }
    });
    (endpoint, server)
}

#[tokio::test]
async fn resumes_after_disconnect_and_token_expiration() {
    check_resubscribe(false).await;
}

#[tokio::test]
async fn handshakes_again_if_refreshed_channel_changes() {
    check_resubscribe(true).await;
}

async fn check_resubscribe(new_channel: bool) {
    let refresh = if new_channel {
        AUTH_REFRESH_NEW
    } else {
        AUTH_REFRESH_SAME
    };
    let (private_api, auth_server) = serve([
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST),
        ("GET /v1/user/subscribe HTTP/1.1", None, refresh),
    ]);
    let empty = r#"{"t":{"t":"12345","r":7},"m":[]}"#;
    let messages = r#"{
        "t":{"t":"67890","r":9},
        "m":[
            {"e":1,"d":"signal"},
            {"d":{"method":"unknown_event","params":[]}},
            {"d":{"method":"spot_order_invalidation","params":{"order_id":[1,2]}}},
            {"d":{"method":"margin_payable_update","params":[{"amount":"100"}]}}
        ]
    }"#;
    let initial = ExpectedSubscribe {
        channel: "channel-a",
        auth: "initial&token",
        tt: "0",
        tr: None,
    };
    let long_poll = ExpectedSubscribe {
        channel: "channel-a",
        auth: "initial&token",
        tt: "12345",
        tr: Some("7"),
    };
    let mut script = vec![
        (initial, Some((200, empty))),
        (long_poll, None),
        // 切断後の再購読はカーソルを引き継がず tt=0 のハンドシェイクからやり直す。
        (initial, Some((403, ""))),
    ];
    if new_channel {
        let refreshed_channel = ExpectedSubscribe {
            channel: "channel-b",
            auth: "refreshed-token",
            tt: "0",
            tr: None,
        };
        script.push((refreshed_channel, Some((200, empty))));
        script.push((
            ExpectedSubscribe {
                channel: "channel-b",
                auth: "refreshed-token",
                tt: "12345",
                tr: Some("7"),
            },
            Some((200, messages)),
        ));
    } else {
        script.push((
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "refreshed-token",
                tt: "0",
                tr: None,
            },
            Some((200, messages)),
        ));
    }
    let (endpoint, pubnub_server) = spawn_pubnub_script(script);

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = BitbankPrivateStream::connect_to(&private_api, endpoint)
            .await
            .unwrap();
        assert!(matches!(
            stream.next_event().await,
            Err(BitbankPrivateStreamError::InvalidEvent)
        ));
        assert!(matches!(
            stream.next_event().await.unwrap(),
            BitbankPrivateEvent::SpotOrderInvalidation(update) if update.order_id.len() == 2
        ));
        assert!(matches!(
            stream.next_event().await.unwrap(),
            BitbankPrivateEvent::MarginPayableUpdate(items) if items[0].amount == "100"
        ));
        assert_eq!(stream.cursor.as_ref().unwrap().timetoken, "67890");
        stream.close();
    })
    .await
    .unwrap();
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();
}

#[tokio::test]
async fn auth_failure_recovers_with_zero_timetoken_handshake_then_long_polls() {
    let (private_api, auth_server) = serve([
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST),
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_REFRESH_SAME),
    ]);
    let initial_handshake = r#"{"t":{"t":"100","r":1},"m":[]}"#;
    let recovered_handshake = r#"{"t":{"t":"200","r":2},"m":[]}"#;
    let event = r#"{
        "t":{"t":"300","r":3},
        "m":[{"d":{"method":"margin_payable_update","params":[{"amount":"42"}]}}]
    }"#;
    let (endpoint, pubnub_server) = spawn_pubnub_script(vec![
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "0",
                tr: None,
            },
            Some((200, initial_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "100",
                tr: Some("1"),
            },
            Some((401, "")),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "refreshed-token",
                tt: "0",
                tr: None,
            },
            Some((200, recovered_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "refreshed-token",
                tt: "200",
                tr: Some("2"),
            },
            Some((200, event)),
        ),
    ]);

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = BitbankPrivateStream::connect_to(&private_api, endpoint)
            .await
            .unwrap();
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Recovered {
                reason: UserStreamResyncReason::TokenRefreshed
            }
        ));
        assert_eq!(stream.cursor.as_ref().unwrap().timetoken, "200");
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Event(BitbankPrivateEvent::MarginPayableUpdate(items))
                if items[0].amount == "42"
        ));
        stream.close();
    })
    .await
    .unwrap();
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();
}

async fn check_transient_failure_recovery(failure: SubscribeResponseScript) {
    let (private_api, auth_server) = serve([("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST)]);
    let initial_handshake = r#"{"t":{"t":"100","r":1},"m":[]}"#;
    let recovered_handshake = r#"{"t":{"t":"200","r":2},"m":[]}"#;
    let event = r#"{
        "t":{"t":"300","r":3},
        "m":[{"d":{"method":"margin_payable_update","params":[{"amount":"42"}]}}]
    }"#;
    let (endpoint, pubnub_server) = spawn_pubnub_script(vec![
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "0",
                tr: None,
            },
            Some((200, initial_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "100",
                tr: Some("1"),
            },
            failure,
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "0",
                tr: None,
            },
            Some((200, recovered_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "200",
                tr: Some("2"),
            },
            Some((200, event)),
        ),
    ]);

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = BitbankPrivateStream::connect_to(&private_api, endpoint)
            .await
            .unwrap();
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Recovered {
                reason: UserStreamResyncReason::TransportError
            }
        ));
        assert_eq!(stream.cursor.as_ref().unwrap().timetoken, "200");
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Event(BitbankPrivateEvent::MarginPayableUpdate(items))
                if items[0].amount == "42"
        ));
        stream.close();
    })
    .await
    .unwrap();
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();
}

#[tokio::test]
async fn transient_http_failure_recovers_with_zero_timetoken_handshake_then_long_polls() {
    check_transient_failure_recovery(Some((503, ""))).await;
}

#[tokio::test]
async fn transport_failure_recovers_with_zero_timetoken_handshake_then_long_polls() {
    check_transient_failure_recovery(None).await;
}

#[tokio::test]
async fn channel_change_recovers_with_zero_timetoken_handshake_then_long_polls() {
    let (private_api, auth_server) = serve([
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST),
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_REFRESH_NEW),
    ]);
    let initial_handshake = r#"{"t":{"t":"100","r":1},"m":[]}"#;
    let recovered_handshake = r#"{"t":{"t":"200","r":2},"m":[]}"#;
    let event = r#"{
        "t":{"t":"300","r":3},
        "m":[{"d":{"method":"margin_payable_update","params":[{"amount":"42"}]}}]
    }"#;
    let (endpoint, pubnub_server) = spawn_pubnub_script(vec![
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "0",
                tr: None,
            },
            Some((200, initial_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-a",
                auth: "initial&token",
                tt: "100",
                tr: Some("1"),
            },
            Some((403, "")),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-b",
                auth: "refreshed-token",
                tt: "0",
                tr: None,
            },
            Some((200, recovered_handshake)),
        ),
        (
            ExpectedSubscribe {
                channel: "channel-b",
                auth: "refreshed-token",
                tt: "200",
                tr: Some("2"),
            },
            Some((200, event)),
        ),
    ]);

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = BitbankPrivateStream::connect_to(&private_api, endpoint)
            .await
            .unwrap();
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Recovered {
                reason: UserStreamResyncReason::ChannelChanged
            }
        ));
        assert_eq!(stream.cursor.as_ref().unwrap().timetoken, "200");
        assert!(matches!(
            stream.next_update(async |_| true).await.unwrap(),
            PrivateStreamUpdate::Event(BitbankPrivateEvent::MarginPayableUpdate(items))
                if items[0].amount == "42"
        ));
        stream.close();
    })
    .await
    .unwrap();
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();
}

#[tokio::test]
async fn stops_handshake_after_auth_refresh_budget_is_exhausted() {
    let (private_api, auth_server) = serve([
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST),
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_REFRESH_SAME),
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_REFRESH_SAME),
        ("GET /v1/user/subscribe HTTP/1.1", None, AUTH_REFRESH_SAME),
    ]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let pubnub_server = std::thread::spawn(move || {
        for _ in 0..4 {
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
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        }
    });

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        BitbankPrivateStream::connect_to(&private_api, endpoint),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(BitbankPrivateStreamError::HttpStatus(403))
    ));
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();
}

#[tokio::test]
async fn routes_private_stream_credentials_through_trading_venue() {
    use crate::bitbank_structs::BitbankChannelAndTokenResponse;
    use crate::order_domain::OrderId;
    use crate::trading_venue::{
        AccountSnapshot, BitbankTradingVenue, CancelOrdersResult, PlacedOrder, PlacementRequest,
        TradingVenue, TradingVenueFuture,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    struct CredentialVenue {
        inner: BitbankTradingVenue,
        credential_calls: Arc<AtomicUsize>,
    }

    impl TradingVenue for CredentialVenue {
        fn account_snapshot<'a>(
            &'a self,
            pair: &'a str,
        ) -> TradingVenueFuture<'a, AccountSnapshot> {
            self.inner.account_snapshot(pair)
        }
        fn place_order(&self, request: PlacementRequest) -> TradingVenueFuture<'_, PlacedOrder> {
            self.inner.place_order(request)
        }
        fn cancel_orders<'a>(
            &'a self,
            pair: &'a str,
            order_ids: Vec<OrderId>,
        ) -> TradingVenueFuture<'a, CancelOrdersResult> {
            self.inner.cancel_orders(pair, order_ids)
        }
        fn private_stream_credentials(
            &self,
        ) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse> {
            self.credential_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.private_stream_credentials()
        }
        fn bitbank_private_stream_source(&self) -> Option<PrivateStreamSource> {
            self.inner
                .bitbank_private_stream_source()
                .map(|source| source.with_trading_venue(self.clone()))
        }
    }

    let (private_api, auth_server) = serve([("GET /v1/user/subscribe HTTP/1.1", None, AUTH_FIRST)]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let pubnub_server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /v2/subscribe/"), "{line}");
        for line in reader.by_ref().lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        let body = r#"{"t":{"t":"12345","r":7},"m":[]}"#;
        write!(
            reader.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });

    let credential_calls = Arc::new(AtomicUsize::new(0));
    let venue = CredentialVenue {
        inner: BitbankTradingVenue::new(private_api).with_private_stream_endpoint(endpoint),
        credential_calls: credential_calls.clone(),
    };
    let source = venue.bitbank_private_stream_source().unwrap();
    let stream = tokio::time::timeout(
        Duration::from_secs(10),
        BitbankPrivateStream::connect_source(&source),
    )
    .await
    .unwrap()
    .unwrap();
    stream.close();
    auth_server.join().unwrap();
    pubnub_server.join().unwrap();

    assert_eq!(credential_calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "live-private-api")]
#[tokio::test]
async fn live_private_stream_subscribe() {
    let private_api = BitbankPrivateApiClient::new(
        std::env::var("BITBANK_API_KEY").expect("BITBANK_API_KEY is required"),
        std::env::var("BITBANK_API_SECRET").expect("BITBANK_API_SECRET is required"),
        None,
    );
    let mut stream = BitbankPrivateStream::connect(&private_api).await.unwrap();
    println!("PubNub initial handshake succeeded");
    stream.subscribe().await.unwrap();
    println!("PubNub follow-up poll succeeded");

    // 口座の操作は行わないため、通知が届いた場合だけデコードする。
    let mut decoded = 0;
    let observation = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = stream.next_event().await.unwrap();
            decoded += 1;
            match event {
                BitbankPrivateEvent::AssetUpdate(_) => println!("Decoded asset update"),
                BitbankPrivateEvent::SpotOrderNew(_) => println!("Decoded new spot order"),
                BitbankPrivateEvent::SpotOrder(_) => println!("Decoded spot order update"),
                _ => println!("Decoded account notification"),
            }
        }
    });
    let _ = observation.await;
    println!("Decoded account notifications: {decoded}");
    stream.close();
}
