//! PubNub を経由する bitbank Private Stream の購読。
//!
//! 仕様は [bitbank Private Stream](https://github.com/bitbankinc/bitbank-api-docs/blob/master/private-stream_JP.md)
//! と [PubNub Subscribe V2](https://www.pubnub.com/docs/sdks/rest-api/subscribe-v-2) を参照。

mod events;
#[cfg(test)]
mod tests;

pub use events::*;

use crate::{
    bitbank_private::BitbankPrivateApiClient,
    bitbank_structs::BitbankChannelAndTokenResponse,
    trading_venue::{TradingVenue, TradingVenueError, TradingVenueFuture},
    user_event::UserStreamResyncReason,
};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::VecDeque, fmt, sync::Arc, time::Duration};

const PUBNUB_ENDPOINT: &str = "https://ps.pndsn.com";
const SUBSCRIBE_KEY: &str = "sub-c-ecebae8e-dd60-11e6-b6b1-02ee2ddab7fe";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(330);
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const MAX_AUTH_REFRESH_ATTEMPTS: u32 = 3;

/// 購読・通知受信のエラー。認証情報、URL、通知本文は保持しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitbankPrivateStreamError {
    /// bitbank の購読情報を取得できなかった。取得できた場合は取引所のエラーコードを含む。
    ChannelAndToken { exchange_code: Option<u64> },
    /// PubNub 用 HTTP クライアントを初期化できなかった。
    ClientBuild,
    /// PubNub との HTTP 通信に失敗した。
    Transport,
    /// PubNub が購読を拒否した。
    HttpStatus(u16),
    /// PubNub の購読レスポンスを解釈できなかった。
    InvalidResponse,
    /// bitbank の通知を解釈できなかった（未対応の通知種別を含む）。
    InvalidEvent,
}

impl fmt::Display for BitbankPrivateStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelAndToken { exchange_code } => {
                f.write_str("bitbank Private Stream channel and token request failed")?;
                if let Some(code) = exchange_code {
                    write!(f, " (bitbank code {code})")?;
                }
                Ok(())
            }
            Self::ClientBuild => f.write_str("PubNub HTTP client initialization failed"),
            Self::Transport => f.write_str("PubNub transport failed"),
            Self::HttpStatus(status) => write!(f, "PubNub subscribe failed (HTTP {status})"),
            Self::InvalidResponse => f.write_str("invalid PubNub subscribe response"),
            Self::InvalidEvent => {
                f.write_str("invalid or unsupported bitbank Private Stream event")
            }
        }
    }
}

impl std::error::Error for BitbankPrivateStreamError {}

impl BitbankPrivateStreamError {
    pub(crate) fn reason_code(self) -> &'static str {
        match self {
            Self::ChannelAndToken { .. } => "channel_and_token_failed",
            Self::ClientBuild => "client_build_failed",
            Self::Transport => "transport_failed",
            Self::HttpStatus(401 | 403) => "http_auth_failed",
            Self::HttpStatus(408) => "http_timeout",
            Self::HttpStatus(429) => "http_rate_limited",
            Self::HttpStatus(500..=599) => "http_server_error",
            Self::HttpStatus(_) => "http_status_error",
            Self::InvalidResponse => "invalid_response",
            Self::InvalidEvent => "invalid_event",
        }
    }

    pub(crate) fn exchange_code(self) -> Option<u64> {
        match self {
            Self::ChannelAndToken { exchange_code } => exchange_code,
            _ => None,
        }
    }

    pub(crate) fn http_status(self) -> Option<u16> {
        match self {
            Self::HttpStatus(status) => Some(status),
            _ => None,
        }
    }

    pub(crate) fn is_retryable_credentials(self) -> bool {
        matches!(
            self,
            Self::ChannelAndToken {
                exchange_code: None | Some(10000 | 10005 | 10007 | 10008 | 10009)
            }
        )
    }

    pub(crate) fn is_retryable_connect(self) -> bool {
        self.is_retryable_credentials() || is_retryable(self)
    }
}

/// 内部用: live venue から `BitbankPrivateStream` を起動するための購読元。
#[doc(hidden)]
#[derive(Clone)]
pub struct PrivateStreamSource {
    credentials_provider: Arc<dyn PrivateStreamCredentials>,
    pub(crate) pubnub_endpoint: Option<Url>,
}

trait PrivateStreamCredentials: Send + Sync {
    fn get_channel_and_token(&self) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse>;
}

impl PrivateStreamCredentials for BitbankPrivateApiClient {
    fn get_channel_and_token(&self) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse> {
        Box::pin(async move {
            BitbankPrivateApiClient::get_channel_and_token(self)
                .await
                .map_err(TradingVenueError::Bitbank)
        })
    }
}

struct VenueCredentials<V>(V);

impl<V: TradingVenue> PrivateStreamCredentials for VenueCredentials<V> {
    fn get_channel_and_token(&self) -> TradingVenueFuture<'_, BitbankChannelAndTokenResponse> {
        self.0.private_stream_credentials()
    }
}

impl PrivateStreamSource {
    pub(crate) fn from_client(
        private_api: BitbankPrivateApiClient,
        pubnub_endpoint: Option<Url>,
    ) -> Self {
        Self {
            credentials_provider: Arc::new(private_api),
            pubnub_endpoint,
        }
    }

    /// Private Stream の認証取得を、指定した venue の
    /// [`TradingVenue::private_stream_credentials`] 経由に切り替える。
    ///
    /// レート制限や共有 QUERY 予算を管理するラッパーが、内側の venue から得た
    /// source に適用する。予算の確保と操作の記録は venue 実装側で行う。
    pub fn with_trading_venue<V: TradingVenue>(self, venue: V) -> Self {
        Self {
            credentials_provider: Arc::new(VenueCredentials(venue)),
            pubnub_endpoint: self.pubnub_endpoint,
        }
    }
}

pub(crate) enum PrivateStreamUpdate {
    Event(BitbankPrivateEvent),
    Recovered { reason: UserStreamResyncReason },
}

/// 1つの bitbank Private Stream の購読。
///
/// `next_event` の呼び出し中にロングポーリングする。受信ループを中断し、
/// `close` を呼ぶかインスタンスを破棄すると購読が終了する。
pub struct BitbankPrivateStream {
    credentials_provider: Arc<dyn PrivateStreamCredentials>,
    http: Client,
    pubnub_endpoint: Url,
    credentials: BitbankChannelAndTokenResponse,
    cursor: Option<Cursor>,
    pending: VecDeque<PubNubMessage>,
    rejected_token: Option<BitbankPrivateStreamError>,
}

#[derive(Deserialize)]
struct Cursor {
    #[serde(rename = "t")]
    timetoken: String,
    #[serde(rename = "r")]
    region: u32,
}

#[derive(Deserialize)]
struct SubscribeResponse {
    #[serde(rename = "t")]
    cursor: Cursor,
    #[serde(rename = "m")]
    messages: Vec<PubNubMessage>,
}

#[derive(Deserialize)]
struct PubNubMessage {
    #[serde(rename = "d")]
    payload: Value,
    #[serde(rename = "e", default)]
    kind: u8,
}

impl BitbankPrivateStream {
    /// bitbank から購読情報を取得し、PubNub の購読を開始する。
    pub async fn connect(
        private_api: &BitbankPrivateApiClient,
    ) -> Result<Self, BitbankPrivateStreamError> {
        Self::connect_to(private_api, Url::parse(PUBNUB_ENDPOINT).unwrap()).await
    }

    pub(crate) async fn connect_to(
        private_api: &BitbankPrivateApiClient,
        pubnub_endpoint: Url,
    ) -> Result<Self, BitbankPrivateStreamError> {
        let source = PrivateStreamSource::from_client(private_api.clone(), Some(pubnub_endpoint));
        Self::connect_source(&source).await
    }

    pub(crate) async fn connect_source(
        source: &PrivateStreamSource,
    ) -> Result<Self, BitbankPrivateStreamError> {
        let endpoint = source
            .pubnub_endpoint
            .clone()
            .unwrap_or_else(|| Url::parse(PUBNUB_ENDPOINT).unwrap());
        let http = Client::builder()
            .connect_timeout(HANDSHAKE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| BitbankPrivateStreamError::ClientBuild)?;
        let credentials = get_credentials(source.credentials_provider.as_ref()).await?;
        let mut stream = Self {
            credentials_provider: source.credentials_provider.clone(),
            http,
            pubnub_endpoint: endpoint,
            credentials,
            cursor: None,
            pending: VecDeque::new(),
            rejected_token: None,
        };
        let mut auth_attempts = 0;
        while let Err(error) = stream.subscribe().await {
            if !is_auth_error(error) {
                return Err(error);
            }
            stream.rejected_token = Some(error);
            stream
                .refresh_rejected_token(error, &mut auth_attempts)
                .await?;
        }
        Ok(stream)
    }

    /// 次の通知を待つ。通信断・一時的な HTTP エラー時は接続回復を確認してから再試行する。
    /// トークンを拒否された場合は最大3回まで再取得し、2回目以降は待機時間を延ばす。
    /// 切断・トークン再取得・チャンネル切替からの再接続では、直前の受信位置を引き継がず
    /// `tt=0` のハンドシェイクで新しいカーソルを取得してから購読を再開する。
    /// 通知のデコードに失敗した場合はその通知のエラーを返し、次回は後続の通知を読む。
    ///
    /// 再接続中の通知は取りこぼすことがある。残高や注文をローカルで管理する場合は、
    /// 必要に応じて REST API で最新の状態と照合する。
    pub async fn next_event(&mut self) -> Result<BitbankPrivateEvent, BitbankPrivateStreamError> {
        loop {
            match self.next_update(async |_| true).await? {
                PrivateStreamUpdate::Event(event) => return Ok(event),
                PrivateStreamUpdate::Recovered { .. } => continue,
            }
        }
    }

    // 最初の一時障害で通知し、通知先が閉じていればリトライを終了する。
    pub(crate) async fn next_update(
        &mut self,
        on_disconnect: impl AsyncFnOnce(UserStreamResyncReason) -> bool,
    ) -> Result<PrivateStreamUpdate, BitbankPrivateStreamError> {
        let mut on_disconnect = Some(on_disconnect);
        let mut retry_delay = INITIAL_RETRY_DELAY;
        let mut auth_attempts = 0;
        let mut had_transport_retry = false;
        let mut had_token_refresh = false;
        let mut channel_changed = false;
        loop {
            while let Some(message) = self.pending.pop_front() {
                // PubNub の通常メッセージに bitbank の通知が入る。
                if message.kind == 0 {
                    return serde_json::from_value(message.payload)
                        .map(PrivateStreamUpdate::Event)
                        .map_err(|_| BitbankPrivateStreamError::InvalidEvent);
                }
            }

            if let Some(error) = self.rejected_token {
                let (changed, retried_credentials) = self
                    .refresh_rejected_token(error, &mut auth_attempts)
                    .await?;
                channel_changed |= changed;
                had_transport_retry |= retried_credentials;
                had_token_refresh = true;
            }

            match self.subscribe().await {
                Ok(()) => {
                    retry_delay = INITIAL_RETRY_DELAY;
                    auth_attempts = 0;
                    let recovery_reason = if channel_changed {
                        Some(UserStreamResyncReason::ChannelChanged)
                    } else if had_transport_retry {
                        Some(UserStreamResyncReason::TransportError)
                    } else if had_token_refresh {
                        Some(UserStreamResyncReason::TokenRefreshed)
                    } else {
                        None
                    };
                    if let Some(reason) = recovery_reason {
                        return Ok(PrivateStreamUpdate::Recovered { reason });
                    }
                }
                Err(error) if is_auth_error(error) => {
                    self.rejected_token = Some(error);
                    // 切断を通知した後の再購読は tt=0 のハンドシェイクで接続回復を確認する。
                    self.cursor = None;
                    if let Some(notify) = on_disconnect.take()
                        && !notify(UserStreamResyncReason::AuthFailed).await
                    {
                        return Err(error);
                    }
                }
                Err(error) if is_retryable(error) => {
                    tracing::warn!(
                        event = "private_stream_retrying",
                        reason_code = error.reason_code(),
                        http_status = error.http_status(),
                        retry_delay_ms = retry_delay.as_millis() as u64,
                        action = "retry_subscribe"
                    );
                    had_transport_retry = true;
                    // 切断を通知した後の再購読は tt=0 のハンドシェイクで接続回復を確認する。
                    self.cursor = None;
                    if let Some(notify) = on_disconnect.take()
                        && !notify(UserStreamResyncReason::TransportError).await
                    {
                        return Err(error);
                    }
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// 購読を終了し、受信バッファと HTTP クライアントを破棄する。
    pub fn close(self) {
        drop(self);
    }

    async fn refresh_rejected_token(
        &mut self,
        rejection: BitbankPrivateStreamError,
        attempts: &mut u32,
    ) -> Result<(bool, bool), BitbankPrivateStreamError> {
        let mut retried_credentials = false;
        while *attempts < MAX_AUTH_REFRESH_ATTEMPTS {
            let delay = match *attempts {
                0 => Duration::ZERO,
                previous => INITIAL_RETRY_DELAY * (1 << (previous - 1)),
            };
            *attempts += 1;
            tracing::warn!(
                event = "private_stream_auth_retry",
                reason_code = rejection.reason_code(),
                http_status = rejection.http_status(),
                attempt = *attempts,
                retry_delay_ms = delay.as_millis() as u64,
                action = "refresh_token"
            );
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            match self.refresh_token().await {
                Ok(changed) => return Ok((changed, retried_credentials)),
                Err(error) if error.is_retryable_credentials() => {
                    retried_credentials = true;
                    let will_retry = *attempts < MAX_AUTH_REFRESH_ATTEMPTS;
                    tracing::warn!(
                        event = "private_stream_retrying",
                        reason_code = error.reason_code(),
                        exchange_code = error.exchange_code(),
                        action = if will_retry {
                            "retry_token_refresh"
                        } else {
                            "stop_retry"
                        }
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Err(rejection)
    }

    async fn refresh_token(&mut self) -> Result<bool, BitbankPrivateStreamError> {
        let credentials = get_credentials(self.credentials_provider.as_ref()).await?;
        let changed = credentials.pubnub_channel != self.credentials.pubnub_channel;
        if changed {
            self.cursor = None;
        }
        self.credentials = credentials;
        self.rejected_token = None;
        Ok(changed)
    }

    async fn subscribe(&mut self) -> Result<(), BitbankPrivateStreamError> {
        let channel = self.credentials.pubnub_channel.as_str();
        let mut url = self.pubnub_endpoint.clone();
        url.path_segments_mut()
            .expect("PubNub endpoint is an HTTP URL")
            .extend(["v2", "subscribe", SUBSCRIBE_KEY, channel, "0"]);
        let mut request = self.http.get(url).query(&[
            ("uuid", channel),
            ("auth", self.credentials.pubnub_token.as_str()),
            (
                "pnsdk",
                concat!("bitbankutil_rs-Rust/", env!("CARGO_PKG_VERSION")),
            ),
        ]);
        request = match &self.cursor {
            Some(cursor) => request
                .timeout(SUBSCRIBE_TIMEOUT)
                .query(&[("tt", &cursor.timetoken)])
                .query(&[("tr", cursor.region)]),
            None => request.timeout(HANDSHAKE_TIMEOUT).query(&[("tt", "0")]),
        };
        let response = request
            .send()
            .await
            .map_err(|_| BitbankPrivateStreamError::Transport)?;
        if response.status() != StatusCode::OK {
            return Err(BitbankPrivateStreamError::HttpStatus(
                response.status().as_u16(),
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| BitbankPrivateStreamError::Transport)?;
        let response: SubscribeResponse = serde_json::from_slice(&bytes)
            .map_err(|_| BitbankPrivateStreamError::InvalidResponse)?;
        if response.cursor.timetoken.is_empty()
            || !response
                .cursor
                .timetoken
                .bytes()
                .all(|byte| byte.is_ascii_digit())
        {
            return Err(BitbankPrivateStreamError::InvalidResponse);
        }
        self.cursor = Some(response.cursor);
        self.pending.extend(response.messages);
        Ok(())
    }
}

async fn get_credentials(
    credentials_provider: &dyn PrivateStreamCredentials,
) -> Result<BitbankChannelAndTokenResponse, BitbankPrivateStreamError> {
    let credentials = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        credentials_provider.get_channel_and_token(),
    )
    .await
    .map_err(|_| BitbankPrivateStreamError::ChannelAndToken {
        exchange_code: None,
    })?
    .map_err(|error| {
        let (_, exchange_code, _) = crate::error_diagnostics::venue(&error);
        BitbankPrivateStreamError::ChannelAndToken { exchange_code }
    })?;
    if credentials.pubnub_channel.is_empty() || credentials.pubnub_token.is_empty() {
        return Err(BitbankPrivateStreamError::ChannelAndToken {
            exchange_code: None,
        });
    }
    Ok(credentials)
}

fn is_auth_error(error: BitbankPrivateStreamError) -> bool {
    matches!(error, BitbankPrivateStreamError::HttpStatus(401 | 403))
}

fn is_retryable(error: BitbankPrivateStreamError) -> bool {
    matches!(
        error,
        BitbankPrivateStreamError::Transport
            | BitbankPrivateStreamError::HttpStatus(408 | 429 | 500..=599)
    )
}
