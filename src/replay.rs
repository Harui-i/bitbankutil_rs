//! 市場データv1の逐次読み込みと、backtestなどの決定的なオフライン実行。
//! 入力形式と実行手順は `docs/offline-replay.md` を参照。
use crate::bitbank_bot::{
    BitbankInboundMessage, BitbankMarketEventConverter, BotEvent, BotRunner, BotStrategy, InputId,
};
use crate::bitbank_private_stream::BitbankPrivateEvent;
use crate::bitbank_structs::*;
use crate::trading_venue::TradingVenue;
use crate::user_event::{UserEvent, UserStreamResyncReason, UserStreamStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, BufRead, BufReader},
    path::Path,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CaptureRecord {
    pub format_version: u32,
    pub exchange: String,
    pub stream: String,
    pub session_id: String,
    pub connection_id: String,
    pub sequence: u64,
    pub received_at_micros: u64,
    #[serde(flatten)]
    pub payload: CapturePayload,
}

enum DecodedBitbank {
    None,
    Public(String, BitbankInboundMessage),
    Private(UserEvent),
}
struct PreparedRecord {
    source: usize,
    record: CaptureRecord,
    bitbank: DecodedBitbank,
}

/// 検証とJSONの解析を一度だけ済ませ、複数のbacktestで再利用する入力。
///
/// 接続メタデータと型付きbitbank入力をRAMに保持する。準備時間は実行時間とは別に計測する。
/// bitbankの生JSONは解析後に破棄し、custom変換が必要な他取引所のJSONだけを保持する。
/// 他取引所のレコードは実行時のcustom変換へ渡す。接続切断・時刻・約定の処理は通常のrun_replayと共通。
pub struct PreparedReplay {
    records: Vec<PreparedRecord>,
    validation: ReplayValidation,
    tails: BTreeMap<usize, i64>,
}
impl PreparedReplay {
    /// 板の復元・市場入力の重複検証も一度だけ行う。時計モデルと先読み幅を固定する。
    /// custom変換は準備時に呼ばれ、結果を反復実行で共有する。
    pub fn compile<C: Clone + Send + 'static>(
        &self,
        config: crate::simulation::SimulationConfig,
        time_model: crate::paper_execution::PaperTimeModel,
        mut custom: impl FnMut(&CaptureRecord) -> io::Result<Option<C>>,
    ) -> io::Result<CompiledReplay<'_, C>> {
        let mut driver = crate::simulation::SimulationDriver::new(config, time_model)
            .map_err(|e| invalid(format!("{e:?}")))?;
        let mut events = crate::simulation::PreparedEvents::new(self.records.len());
        let mut private_disconnected = HashSet::new();
        for entry in &self.records {
            let record = &entry.record;
            let received = (record.received_at_micros / 1000) as i64;
            let id = Some(InputId {
                session_id: record.session_id.clone(),
                sequence: record.sequence,
            });
            let result = match &record.payload {
                CapturePayload::Connected { .. }
                    if record.exchange == "bitbank" && record.stream == "private" =>
                {
                    let status = if private_disconnected.contains(&entry.source) {
                        UserStreamStatus::Reconnected {
                            reason: UserStreamResyncReason::CaptureGap,
                        }
                    } else {
                        UserStreamStatus::Connected
                    };
                    Some(driver.admit_event(
                        received,
                        id,
                        BotEvent::User(UserEvent::StreamStatus(status)),
                    ))
                }
                CapturePayload::Disconnected { .. }
                    if record.exchange == "bitbank" && record.stream == "private" =>
                {
                    private_disconnected.insert(entry.source);
                    Some(driver.admit_event(
                        received,
                        id,
                        BotEvent::User(UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                            reason: UserStreamResyncReason::CaptureGap,
                        })),
                    ))
                }
                CapturePayload::Message { .. }
                    if record.exchange == "bitbank" && record.stream == "public" =>
                {
                    match &entry.bitbank {
                        DecodedBitbank::Public(pair, message) => Some(driver.admit_bitbank(
                            received,
                            id,
                            format!("{}:{}", entry.source, record.connection_id),
                            pair.clone(),
                            message.clone(),
                        )),
                        _ => None,
                    }
                }
                CapturePayload::Message { .. }
                    if record.exchange == "bitbank" && record.stream == "private" =>
                {
                    match &entry.bitbank {
                        DecodedBitbank::Private(event) => {
                            Some(driver.admit_event(received, id, BotEvent::User(event.clone())))
                        }
                        _ => None,
                    }
                }
                CapturePayload::Message { .. } => custom(record)?
                    .map(|event| driver.admit_event(received, id, BotEvent::Custom(event))),
                _ => None,
            };
            let admission = result.map(|result| driver.take_admission(result, &mut events));
            events.admissions.push(admission);
        }
        driver.compile_markets(&mut events);
        Ok(CompiledReplay {
            input: self,
            config,
            time_model,
            events,
        })
    }
    pub fn new(
        input: impl IntoIterator<Item = io::Result<(usize, CaptureRecord)>>,
    ) -> io::Result<Self> {
        let mut result = Self {
            records: Vec::new(),
            validation: ReplayValidation::default(),
            tails: BTreeMap::new(),
        };
        for item in input {
            let (source, mut record) = item?;
            result.validation.validate(source, &record)?;
            let time = i64::try_from(record.received_at_micros / 1000).map_err(invalid)?;
            let bitbank = match &record.payload {
                CapturePayload::Message { message }
                    if record.exchange == "bitbank" && record.stream == "public" =>
                {
                    match decode_bitbank(message)? {
                        Some((pair, msg)) => DecodedBitbank::Public(pair, msg),
                        None => DecodedBitbank::None,
                    }
                }
                CapturePayload::Message { message }
                    if record.exchange == "bitbank" && record.stream == "private" =>
                {
                    match decode_bitbank_private(message)? {
                        Some(event) => DecodedBitbank::Private(event),
                        None => DecodedBitbank::None,
                    }
                }
                _ => DecodedBitbank::None,
            };
            if record.exchange == "bitbank"
                && let CapturePayload::Message { message } = &mut record.payload
            {
                // bitbankは実行時に必ず解析済み入力を使い、custom変換には渡さない。
                *message = Value::Null;
            }
            result.tails.insert(source, time);
            result.records.push(PreparedRecord {
                source,
                record,
                bitbank,
            });
        }
        Ok(result)
    }
    pub fn len(&self) -> usize {
        self.records.len()
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// PaperTradingVenue等のsimulation対応venueを使うランナーで再生する。
    pub async fn run<S: BotStrategy<V>, V: TradingVenue>(
        &self,
        runner: &mut BotRunner<S, V>,
        options: ReplayOptions,
        cancel: &std::sync::atomic::AtomicBool,
        custom: impl FnMut(&CaptureRecord) -> io::Result<Option<S::CustomEvent>>,
    ) -> ReplayReport
    where
        S::CustomEvent: Clone,
    {
        let Some(config) = runner.venue().simulation_config() else {
            return replay_error("prepared replay requires a simulation venue");
        };
        match self.compile(config, runner.venue().simulation_time_model(), custom) {
            Ok(compiled) => compiled.run(runner, options, cancel).await,
            Err(error) => replay_error(error),
        }
    }
}

/// 戦略に依存しない板イベントを共有する反復backtest用入力。
/// 残高・注文・約定待ち行列・戦略ハンドラーは毎回新たに実行する。
pub struct CompiledReplay<'a, C> {
    input: &'a PreparedReplay,
    config: crate::simulation::SimulationConfig,
    time_model: crate::paper_execution::PaperTimeModel,
    events: crate::simulation::PreparedEvents<C>,
}
impl<C: Clone + Send + 'static> CompiledReplay<'_, C> {
    /// 同期コマンド戦略を、既存の市場順序・先読み・終了判定で実行する。
    pub async fn run_commands<S: crate::event_strategy::EventStrategy<CustomEvent = C>>(
        &self,
        runner: &mut crate::event_strategy::EventRunner<S>,
        options: ReplayOptions,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> ReplayReport {
        use crate::simulation::ReplayRuntime;
        if runner.simulation_config() != Some(self.config)
            || runner.simulation_time_model() != self.time_model
        {
            return ReplayReport {
                error: Some("compiled replay simulation configuration mismatch".into()),
                incomplete: true,
                end_reason: ReplayEndReason::Error,
                ..Default::default()
            };
        }
        let mut admissions = self.events.admissions.iter();
        run_validated_simulation_replay(
            runner,
            self.input
                .records
                .iter()
                .map(|r| Ok(SimulationRecord::Prepared(r))),
            ReplaySetup {
                validation: &self.input.validation,
                tails: &self.input.tails,
                report: ReplayReport {
                    input_exhausted: true,
                    ..Default::default()
                },
                options,
                cancel,
            },
            |driver| {
                admissions
                    .next()
                    .unwrap()
                    .as_ref()
                    .map(|a| driver.admit_prepared(a, &self.events))
            },
        )
        .await
    }
    pub async fn run<S: BotStrategy<V, CustomEvent = C>, V: TradingVenue>(
        &self,
        runner: &mut BotRunner<S, V>,
        options: ReplayOptions,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> ReplayReport {
        if runner.venue().simulation_config() != Some(self.config)
            || runner.venue().simulation_time_model() != self.time_model
        {
            return ReplayReport {
                error: Some("compiled replay simulation configuration mismatch".into()),
                incomplete: true,
                end_reason: ReplayEndReason::Error,
                ..Default::default()
            };
        }
        let mut admissions = self.events.admissions.iter();
        run_validated_simulation_replay(
            runner,
            self.input
                .records
                .iter()
                .map(|r| Ok(SimulationRecord::Prepared(r))),
            ReplaySetup {
                validation: &self.input.validation,
                tails: &self.input.tails,
                report: ReplayReport {
                    input_exhausted: true,
                    ..Default::default()
                },
                options,
                cancel,
            },
            |driver| {
                admissions
                    .next()
                    .unwrap()
                    .as_ref()
                    .map(|admission| driver.admit_prepared(admission, &self.events))
            },
        )
        .await
    }
}

enum SimulationRecord<'a, C> {
    Prepared(&'a PreparedRecord),
    Block {
        block: std::sync::Arc<CompiledBlock<C>>,
        index: usize,
    },
}
impl<C> SimulationRecord<'_, C> {
    fn received_at_micros(&self) -> u64 {
        self.parts().1.received_at_micros
    }
    fn parts(&self) -> (usize, &CaptureRecord) {
        match self {
            Self::Prepared(r) => (r.source, &r.record),
            Self::Block { block, index } => {
                let (source, record) = &block.records[*index];
                (*source, record)
            }
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapturePayload {
    Connected {
        endpoint: String,
        subscriptions: Vec<String>,
    },
    Message {
        message: Value,
    },
    Disconnected {
        reason: String,
    },
}
#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub sources: Vec<SourceSpec>,
}
#[derive(Debug, Deserialize)]
pub struct SourceSpec {
    pub session_id: String,
    pub exchange: String,
    pub stream: String,
    pub files: Vec<String>,
}
// ファイル入力と呼び出し元が渡す入力に共通するセッション・接続の検証。
#[derive(Default)]
struct SourceValidation {
    identity: Option<(String, String, String)>,
    sequence: u64,
    time: u64,
    active: HashSet<String>,
    subscriptions: BTreeMap<String, std::collections::BTreeSet<String>>,
}
impl SourceValidation {
    fn validate(&mut self, r: &CaptureRecord) -> io::Result<()> {
        if r.format_version != 1 {
            return Err(invalid("unsupported format version"));
        }
        if !matches!(
            (r.exchange.as_str(), r.stream.as_str()),
            ("bitbank", "public") | ("bitbank", "private") | ("bybit", "linear")
        ) {
            return Err(invalid("unsupported exchange/stream"));
        }
        let identity = (r.session_id.clone(), r.exchange.clone(), r.stream.clone());
        if self
            .identity
            .as_ref()
            .is_some_and(|expected| expected != &identity)
        {
            return Err(invalid("source identity mismatch"));
        }
        if self.sequence.checked_add(1) != Some(r.sequence) {
            return Err(invalid("sequence mismatch"));
        }
        if r.received_at_micros < self.time {
            return Err(invalid("received time reversed"));
        }
        match &r.payload {
            CapturePayload::Connected { subscriptions, .. } => {
                if self.subscriptions.contains_key(&r.connection_id) {
                    return Err(invalid("reused connection"));
                }
                self.subscriptions.insert(
                    r.connection_id.clone(),
                    subscriptions.iter().cloned().collect(),
                );
                self.active.insert(r.connection_id.clone());
            }
            CapturePayload::Message { .. } => {
                if !self.active.contains(&r.connection_id) {
                    return Err(invalid("message outside connection"));
                }
            }
            CapturePayload::Disconnected { reason } => {
                if !matches!(
                    reason.as_str(),
                    "transport_closed" | "scheduled_refresh" | "shutdown" | "capture_gap"
                ) || !self.active.contains(&r.connection_id)
                {
                    return Err(invalid("invalid disconnect"));
                }
                self.active.remove(&r.connection_id);
            }
        }
        self.identity = Some(identity);
        self.sequence = r.sequence;
        self.time = r.received_at_micros;
        Ok(())
    }
}
#[derive(Default)]
struct ReplayValidation {
    sources: BTreeMap<usize, SourceValidation>,
    sessions: BTreeMap<String, usize>,
    last_key: Option<(u64, usize, u64)>,
}
impl ReplayValidation {
    fn validate(&mut self, source: usize, r: &CaptureRecord) -> io::Result<()> {
        let key = (r.received_at_micros, source, r.sequence);
        if self.last_key.is_some_and(|previous| key < previous) {
            return Err(invalid("merge order reversed"));
        }
        if self
            .sessions
            .get(&r.session_id)
            .is_some_and(|index| *index != source)
        {
            return Err(invalid("session assigned to multiple sources"));
        }
        self.sources.entry(source).or_default().validate(r)?;
        self.sessions.insert(r.session_id.clone(), source);
        self.last_key = Some(key);
        Ok(())
    }
}
struct Source {
    files: std::collections::VecDeque<String>,
    reader: Option<Box<dyn BufRead + Send>>,
    base: std::path::PathBuf,
    file: String,
    line: usize,
    validation: SourceValidation,
    head: Option<CaptureRecord>,
}
impl Source {
    fn next(&mut self) -> io::Result<Option<CaptureRecord>> {
        loop {
            if self.reader.is_none() {
                let Some(file) = self.files.pop_front() else {
                    return Ok(None);
                };
                self.reader = Some(Box::new(BufReader::new(std::fs::File::open(
                    self.base.join(&file),
                )?)));
                self.file = file;
                self.line = 0;
            }
            let mut line = String::new();
            if self.reader.as_mut().unwrap().read_line(&mut line)? == 0 {
                self.reader = None;
                continue;
            }
            self.line += 1;
            let result = (|| {
                if !line.ends_with('\n') {
                    return Err(invalid("missing final newline"));
                }
                let r: CaptureRecord = serde_json::from_str(&line).map_err(invalid)?;
                self.validation.validate(&r)?;
                Ok(r)
            })();
            return result.map(Some).map_err(|e: io::Error| {
                invalid(format!(
                    "{}:{} session {}: {e}",
                    self.file,
                    self.line,
                    self.validation
                        .identity
                        .as_ref()
                        .map(|i| i.0.as_str())
                        .unwrap_or("unknown")
                ))
            });
        }
    }
}
fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}
/// manifestで指定した各sourceからレコードを逐次読み込み、受信時刻順にマージする。
/// 各sourceで保持する未処理レコードは1件で、ファイル境界でも状態を維持する。
pub struct ReplayInput {
    sources: Vec<Source>,
    failed: bool,
}
impl ReplayInput {
    /// manifestを開く。sourceのファイルパスはmanifestのディレクトリを基準に解決する。
    /// manifestを開けない場合や形式が不正な場合はエラーを返す。レコードは反復時に読み込み、検証する。
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let manifest: Manifest =
            serde_json::from_reader(std::fs::File::open(path)?).map_err(invalid)?;
        if manifest.format_version != 1 {
            return Err(invalid("unsupported manifest version"));
        }
        let mut ids = HashSet::new();
        let mut sources = Vec::new();
        for spec in manifest.sources {
            if !ids.insert(spec.session_id.clone()) {
                return Err(invalid("duplicate session"));
            }
            sources.push(Source {
                files: spec.files.clone().into(),
                reader: None,
                base: path.parent().unwrap_or(Path::new(".")).into(),
                file: String::new(),
                line: 0,
                validation: SourceValidation {
                    identity: Some((
                        spec.session_id.clone(),
                        spec.exchange.clone(),
                        spec.stream.clone(),
                    )),
                    ..Default::default()
                },
                head: None,
            });
        }
        Ok(Self {
            sources,
            failed: false,
        })
    }
}
impl Iterator for ReplayInput {
    type Item = io::Result<(usize, CaptureRecord)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        for source in &mut self.sources {
            if source.head.is_none() {
                match source.next() {
                    Ok(head) => source.head = head,
                    Err(e) => {
                        self.failed = true;
                        return Some(Err(e));
                    }
                }
            }
        }
        let index = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                s.head
                    .as_ref()
                    .map(|r| ((r.received_at_micros, i, r.sequence), i))
            })
            .min()
            .map(|(_, i)| i)?;
        Some(Ok((index, self.sources[index].head.take().unwrap())))
    }
}
/// BitbankのコールバックJSONを通貨ペアとメッセージに変換する。
/// メッセージ以外や未知のチャネルは `Ok(None)`、必要なフィールドや既知チャネルのデータが不正ならエラーを返す。
pub fn decode_bitbank(raw: &Value) -> io::Result<Option<(String, BitbankInboundMessage)>> {
    if raw.get(0).and_then(Value::as_str) != Some("message") {
        return Ok(None);
    }
    let room = raw
        .get(1)
        .and_then(|v| v.get("room_name"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                crate::telemetry::DecodeDiagnostic {
                    reason_code: "missing_field",
                    field: "room_name".into(),
                },
            )
        })?;
    let data = raw
        .get(1)
        .and_then(|v| v.get("message"))
        .and_then(|v| v.get("data"))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                crate::telemetry::DecodeDiagnostic {
                    reason_code: "missing_field",
                    field: "message.data".into(),
                },
            )
        })?;
    macro_rules! parse {
        ($t:ty) => {
            crate::telemetry::decode_value::<$t>(data.clone())?
        };
    }
    let (prefix, message) = if room.starts_with("depth_whole_") {
        (
            "depth_whole_",
            BitbankInboundMessage::DepthWhole(parse!(BitbankDepthWhole)),
        )
    } else if room.starts_with("depth_diff_") {
        (
            "depth_diff_",
            BitbankInboundMessage::DepthDiff(parse!(BitbankDepthDiff)),
        )
    } else if room.starts_with("transactions_") {
        (
            "transactions_",
            BitbankInboundMessage::Transactions(parse!(BitbankTransactionsData).transactions),
        )
    } else if room.starts_with("ticker_") {
        (
            "ticker_",
            BitbankInboundMessage::Ticker(parse!(BitbankTickerResponse)),
        )
    } else if room.starts_with("circuit_break_info_") {
        (
            "circuit_break_info_",
            BitbankInboundMessage::CircuitBreakInfo(parse!(BitbankCircuitBreakInfo)),
        )
    } else {
        return Ok(None);
    };
    Ok(Some((room[prefix.len()..].to_owned(), message)))
}

/// bitbank Private Stream の通知 JSON（`{"method": ..., "params": ...}`）を [`UserEvent`] に変換する。
///
/// JSON オブジェクト以外（例: 終端合わせ用の `["heartbeat"]` マーカー）や、
/// 共通の現物注文・約定・残高モデルに含まれない通知種別（販売所・入出金・信用取引）は `Ok(None)` を返す。
/// 必須フィールド欠落・型不正・数値変換エラーは `InvalidData` エラーを返す。
pub fn decode_bitbank_private(raw: &Value) -> io::Result<Option<UserEvent>> {
    if !raw.is_object() {
        return Ok(None);
    }
    let event: BitbankPrivateEvent = crate::telemetry::decode_value(raw.clone())?;
    UserEvent::try_from_bitbank_private(&event).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            crate::telemetry::DecodeDiagnostic {
                reason_code: error.reason_code(),
                field: error.field().unwrap_or("event").to_owned(),
            },
        )
    })
}
#[derive(Debug, serde::Serialize)]
pub struct ReplayGap {
    pub source_index: usize,
    pub connection_id: String,
    pub reason: String,
    pub subscriptions: std::collections::BTreeSet<String>,
    pub start: InputId,
    pub end: Option<InputId>,
}
/// EOFは評価範囲の自動延長を行わない。EndTimeは指定境界まで評価済み。
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayEndReason {
    #[default]
    Eof,
    EndTime,
    Disconnected,
    Error,
    Interrupted,
}

/// 終了時刻はローカル仮想時計のms単位。境界と同時刻のイベントを含む。
#[derive(Debug, Default, Clone, Copy)]
pub struct ReplayOptions {
    pub recovery: bool,
    pub end_time_ms: Option<i64>,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ReplayReport {
    pub settlement: Option<crate::paper_execution::PaperSettlementStatus>,
    pub simulation: Option<crate::simulation::SimulationReport>,
    pub end_reason: ReplayEndReason,
    pub input_exhausted: bool,
    pub final_time_ms: Option<i64>,
    pub pending_scheduled: Vec<crate::bitbank_bot::ScheduledEventInfo>,
    pub pending_handler: bool,
    pub pending_deliveries: usize,
    pub records: usize,
    pub incomplete: bool,
    pub interrupted: bool,
    pub gaps: Vec<ReplayGap>,
    pub last_input: Option<InputId>,
    pub error: Option<String>,
}
#[derive(Default)]
pub struct ReplayAdapter {
    books: BTreeMap<(usize, String, String), BitbankMarketEventConverter>,
    trades: BTreeMap<(String, i64), crate::market_event::MarketTrade>,
    private_disconnected: HashSet<usize>,
}
impl ReplayAdapter {
    pub fn adapt<C>(
        &mut self,
        source: usize,
        record: &CaptureRecord,
        custom: &mut impl FnMut(&CaptureRecord) -> io::Result<Option<C>>,
    ) -> io::Result<Option<BotEvent<C>>> {
        match &record.payload {
            CapturePayload::Disconnected { .. } => {
                self.books
                    .retain(|(s, c, _), _| *s != source || c != &record.connection_id);
                if record.exchange == "bitbank" && record.stream == "private" {
                    self.private_disconnected.insert(source);
                    return Ok(Some(BotEvent::User(UserEvent::StreamStatus(
                        UserStreamStatus::Disconnected {
                            reason: UserStreamResyncReason::CaptureGap,
                        },
                    ))));
                }
                Ok(None)
            }
            CapturePayload::Connected { .. } => {
                if record.exchange == "bitbank" && record.stream == "private" {
                    let status = if self.private_disconnected.contains(&source) {
                        UserStreamStatus::Reconnected {
                            reason: UserStreamResyncReason::CaptureGap,
                        }
                    } else {
                        UserStreamStatus::Connected
                    };
                    return Ok(Some(BotEvent::User(UserEvent::StreamStatus(status))));
                }
                Ok(None)
            }
            CapturePayload::Message { message }
                if record.exchange == "bitbank" && record.stream == "public" =>
            {
                let Some((pair, message)) = decode_bitbank(message)? else {
                    return Ok(None);
                };
                let converter = self
                    .books
                    .entry((source, record.connection_id.clone(), pair.clone()))
                    .or_insert_with(|| BitbankMarketEventConverter::new(pair.clone()));
                let mut event = converter
                    .convert(message)
                    .map_err(|e| invalid(format!("{e:?}")))?;
                if let Some(crate::market_event::MarketEvent::Transactions {
                    transactions, ..
                }) = &mut event
                {
                    let mut filtered = Vec::new();
                    for trade in transactions.drain(..) {
                        let key = (pair.clone(), trade.transaction_id);
                        if let Some(old) = self.trades.get(&key) {
                            if old != &trade {
                                return Err(invalid("conflicting transaction ID"));
                            }
                        } else {
                            self.trades.insert(key, trade.clone());
                            filtered.push(trade);
                        }
                    }
                    *transactions = filtered;
                    if transactions.is_empty() {
                        return Ok(None);
                    }
                }
                Ok(event.map(BotEvent::Market))
            }
            CapturePayload::Message { message }
                if record.exchange == "bitbank" && record.stream == "private" =>
            {
                Ok(decode_bitbank_private(message)?.map(BotEvent::User))
            }
            CapturePayload::Message { .. } => custom(record).map(|c| c.map(BotEvent::Custom)),
        }
    }
}
fn replay_error(error: impl std::fmt::Display) -> ReplayReport {
    ReplayReport {
        error: Some(error.to_string()),
        incomplete: true,
        end_reason: ReplayEndReason::Error,
        ..Default::default()
    }
}
/// Execute a simulation using lookahead-safe compiled blocks. Inspect immutable
/// input once with StreamingReplayMetadata, then supply the same records here.
/// No raw JSONL spool or full-period prepared allocation is created.
pub async fn run_replay<S, V, I, D>(
    runner: &mut BotRunner<S, V>,
    input: I,
    metadata: &StreamingReplayMetadata,
    recovery: bool,
    cancel: &std::sync::atomic::AtomicBool,
    custom: D,
) -> ReplayReport
where
    S: BotStrategy<V>,
    V: TradingVenue,
    S::CustomEvent: Clone + Sync,
    I: IntoIterator<Item = io::Result<(usize, CaptureRecord)>> + Send + 'static,
    I::IntoIter: Send,
    D: FnMut(&CaptureRecord) -> io::Result<Option<S::CustomEvent>> + Send + 'static,
{
    run_replay_with_options(
        runner,
        input,
        metadata,
        ReplayOptions {
            recovery,
            end_time_ms: None,
        },
        cancel,
        custom,
    )
    .await
}
/// As run_replay, with an explicit evaluation cutoff. Source validation and
/// terminal receipt clocks come from the supplied preflight metadata.
pub async fn run_replay_with_options<S, V, I, D>(
    runner: &mut BotRunner<S, V>,
    input: I,
    metadata: &StreamingReplayMetadata,
    options: ReplayOptions,
    cancel: &std::sync::atomic::AtomicBool,
    custom: D,
) -> ReplayReport
where
    S: BotStrategy<V>,
    V: TradingVenue,
    S::CustomEvent: Clone + Sync,
    I: IntoIterator<Item = io::Result<(usize, CaptureRecord)>> + Send + 'static,
    I::IntoIter: Send,
    D: FnMut(&CaptureRecord) -> io::Result<Option<S::CustomEvent>> + Send + 'static,
{
    run_streaming_compiled(
        runner,
        input,
        metadata,
        options,
        cancel,
        custom,
        BlockOptions::default(),
    )
    .await
}

/// Deliver captures directly to a non-simulation runner. This is a transport/
/// callback test adapter, not an exchange-timeline backtest implementation.
/// 市場データを検証し、受信時刻に従って戦略へ配送する。
/// `input` は `(受信時刻、source番号、sequence)` 順に渡す。`custom` はBitbank以外のメッセージを変換する。
/// 切断時は `recovery` がfalseなら停止し、trueなら欠損を記録して継続する。
/// `cancel` は入力の境界で確認する。入力や戦略のエラー、欠損、中断は戻り値に記録する。
/// 詳しい入力形式と完了条件は `docs/offline-replay.md` を参照。
pub async fn run_capture_replay<S: BotStrategy<V>, V: TradingVenue>(
    runner: &mut BotRunner<S, V>,
    input: impl IntoIterator<Item = io::Result<(usize, CaptureRecord)>>,
    recovery: bool,
    cancel: &std::sync::atomic::AtomicBool,
    custom: impl FnMut(&CaptureRecord) -> io::Result<Option<S::CustomEvent>>,
) -> ReplayReport {
    run_capture_replay_with_options(
        runner,
        input,
        ReplayOptions {
            recovery,
            end_time_ms: None,
        },
        cancel,
        custom,
    )
    .await
}

/// 予約イベントと市場入力を交互に実行する。失敗・中断では予約を停止し、結果に残す。
/// 同じms内は市場入力を元のマージ順で優先し、その後に予約を採番順で実行する。
pub async fn run_capture_replay_with_options<S: BotStrategy<V>, V: TradingVenue>(
    runner: &mut BotRunner<S, V>,
    input: impl IntoIterator<Item = io::Result<(usize, CaptureRecord)>>,
    options: ReplayOptions,
    cancel: &std::sync::atomic::AtomicBool,
    mut custom: impl FnMut(&CaptureRecord) -> io::Result<Option<S::CustomEvent>>,
) -> ReplayReport {
    if runner.venue().simulation_config().is_some() {
        return replay_error(
            "capture replay does not support simulation; use run_replay with preflight metadata",
        );
    }
    let recovery = options.recovery;
    let mut report = ReplayReport::default();
    let mut adapter = ReplayAdapter::default();
    let mut validation = ReplayValidation::default();
    if options
        .end_time_ms
        .zip(runner.now_ms())
        .is_some_and(|(end, now)| end < now)
    {
        report.error = Some("end time precedes runner clock".into());
    }
    let mut input = input.into_iter();
    while report.error.is_none() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            report.interrupted = true;
            break;
        }
        let Some(item) = input.next() else {
            report.input_exhausted = true;
            break;
        };
        let (source, record) = match item {
            Ok(v) => v,
            Err(e) => {
                report.error = Some(e.to_string());
                break;
            }
        };
        let id = InputId {
            session_id: record.session_id.clone(),
            sequence: record.sequence,
        };
        if let Err(error) = validation.validate(source, &record) {
            report.last_input = Some(id.clone());
            report.error = Some(format!("source {source} {id:?}: {error}"));
            break;
        }
        let time = match i64::try_from(record.received_at_micros / 1000) {
            Ok(t) => t,
            Err(_) => {
                report.error = Some("time overflow".into());
                break;
            }
        };
        let boundary = options.end_time_ms.map_or(time, |end| end.min(time));
        while runner
            .next_internal_time()
            .is_some_and(|t| t < time && t <= boundary)
        {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                report.interrupted = true;
                break;
            }
            if let Err(e) = runner.process_next_internal(recovery).await {
                report.error = Some(format!("{e:?}"));
                break;
            }
        }
        // 最後の予約で中断された場合も、次入力へ進む前に観測する。
        report.interrupted |= cancel.load(std::sync::atomic::Ordering::Relaxed);
        if report.interrupted || report.error.is_some() {
            break;
        }
        if options.end_time_ms.is_some_and(|end| time > end) {
            report.end_reason = ReplayEndReason::EndTime;
            break;
        }
        report.last_input = Some(id.clone());
        if let Err(e) = runner.advance_time(time) {
            report.error = Some(format!("{e:?}"));
            break;
        }

        if matches!(record.payload, CapturePayload::Disconnected { .. }) {
            runner
                .venue()
                .mark_market_incomplete("replay input disconnected");
            report.incomplete = true;
            let reason = match &record.payload {
                CapturePayload::Disconnected { reason } => reason.clone(),
                _ => unreachable!(),
            };
            report.gaps.push(ReplayGap {
                source_index: source,
                connection_id: record.connection_id.clone(),
                reason,
                subscriptions: validation.sources[&source].subscriptions[&record.connection_id]
                    .clone(),
                start: id.clone(),
                end: None,
            });
            if !recovery {
                report.end_reason = ReplayEndReason::Disconnected;
                break;
            }
        }
        if let CapturePayload::Connected { subscriptions, .. } = &record.payload {
            let subscriptions: std::collections::BTreeSet<_> =
                subscriptions.iter().cloned().collect();
            let candidates: Vec<_> = report
                .gaps
                .iter_mut()
                .filter(|gap| {
                    gap.source_index == source
                        && gap.end.is_none()
                        && !subscriptions.is_empty()
                        && gap.subscriptions == subscriptions
                })
                .collect();
            // 同じ購読集合の切断が複数ある場合は対応を特定できない。
            // 再接続との対応が一意な欠損だけを終了する。
            if candidates.len() == 1 {
                candidates.into_iter().next().unwrap().end = Some(id.clone());
            }
        }
        let event = match adapter.adapt(source, &record, &mut custom) {
            Ok(e) => e,
            Err(e) => {
                report.error = Some(format!("{id:?}: {e}"));
                break;
            }
        };
        if let Some(event) = event {
            let result = runner.submit_replay(time, Some(id), event, recovery).await;
            if let Err(e) = result {
                report.error = Some(format!("{e:?}"));
                break;
            }
        }
        report.records += 1;
    }
    // EOFだけでは最終入力を越えない。明示境界だけが市場のない区間を延長する。
    if report.error.is_none()
        && !report.interrupted
        && report.end_reason != ReplayEndReason::Disconnected
    {
        let end = options.end_time_ms.or(runner.now_ms());
        if let Some(end) = end {
            while runner.next_internal_time().is_some_and(|t| t <= end) {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    report.interrupted = true;
                    break;
                }
                if let Err(e) = runner.process_next_internal(recovery).await {
                    report.error = Some(format!("{e:?}"));
                    break;
                }
            }
            report.interrupted |= cancel.load(std::sync::atomic::Ordering::Relaxed);
            if report.error.is_none() && !report.interrupted {
                if let Err(e) = runner.advance_time(end) {
                    report.error = Some(format!("{e:?}"));
                } else if options.end_time_ms.is_some() {
                    report.end_reason = ReplayEndReason::EndTime;
                }
            }
        }
    }
    if report.error.is_some() {
        report.end_reason = ReplayEndReason::Error;
    } else if report.interrupted {
        report.end_reason = ReplayEndReason::Interrupted;
    }
    report.final_time_ms = runner.now_ms();
    report.pending_scheduled = runner.pending_scheduled();
    report.pending_handler = runner.handler_pending();
    report.pending_deliveries = runner.pending_delivery_count();
    report.incomplete |= report.pending_handler || report.pending_deliveries > 0;
    runner.stop_pending_handler();
    report.incomplete |= report.error.is_some() || report.interrupted;
    if report.error.is_some() || report.interrupted {
        runner
            .venue()
            .mark_market_incomplete("replay error or interruption");
    }
    report.settlement = runner.venue().paper_settlement_status();
    report.incomplete |= report.settlement.as_ref().is_some_and(|s| s.unsettled);
    if let Some(recorder) = runner.venue().recorder() {
        recorder.record_lazy("replay_outcome", || serde_json::json!({
            "settlement":report.settlement.as_ref().map(|s| s.recording_summary()),
            "end_reason":report.end_reason,"input_exhausted":report.input_exhausted,
            "final_time_ms":report.final_time_ms,"pending_scheduled":report.pending_scheduled,
            "pending_handler":report.pending_handler,"pending_deliveries":report.pending_deliveries,
            "records":report.records,"incomplete":report.incomplete,"interrupted":report.interrupted,
            "gaps":report.gaps,"last_input":report.last_input,"error":report.error}));
    }
    report
}

/// Source validation and terminal clocks for a preflight-scanned immutable replay.
#[derive(Default)]
pub struct StreamingReplayMetadata {
    validation: ReplayValidation,
    tails: BTreeMap<usize, i64>,
}
impl StreamingReplayMetadata {
    pub fn scan(
        input: impl IntoIterator<Item = io::Result<(usize, CaptureRecord)>>,
    ) -> io::Result<Self> {
        let mut metadata = Self::default();
        for record in input {
            let (source, record) = record?;
            metadata.observe(source, &record)?;
        }
        Ok(metadata)
    }

    /// For an explicitly clipped receive window whose caller has verified coverage.
    /// The input MUST end with clock-only markers at this horizon for every source.
    pub fn close_window(&mut self, horizon_ms: i64) {
        for tail in self.tails.values_mut() {
            *tail = horizon_ms;
        }
    }

    pub fn observe(&mut self, source: usize, record: &CaptureRecord) -> io::Result<()> {
        self.validation.validate(source, record)?;
        self.tails.insert(
            source,
            i64::try_from(record.received_at_micros / 1000).map_err(invalid)?,
        );
        Ok(())
    }
}
struct ReplaySetup<'a> {
    validation: &'a ReplayValidation,
    tails: &'a BTreeMap<usize, i64>,
    report: ReplayReport,
    options: ReplayOptions,
    cancel: &'a std::sync::atomic::AtomicBool,
}

async fn run_validated_simulation_replay<'a, R: crate::simulation::ReplayRuntime>(
    runner: &mut R,
    records: impl Iterator<Item = io::Result<SimulationRecord<'a, R::CustomEvent>>>,
    setup: ReplaySetup<'_>,
    mut compiled: impl FnMut(
        &mut crate::simulation::SimulationDriver<R::CustomEvent>,
    ) -> Option<Result<(), String>>,
) -> ReplayReport {
    let ReplaySetup {
        validation,
        tails,
        mut report,
        options,
        cancel,
    } = setup;
    let config = runner.simulation_config().unwrap();
    let mut driver =
        match crate::simulation::SimulationDriver::new(config, runner.simulation_time_model()) {
            Ok(driver) => driver,
            Err(e) => {
                report.error = Some(format!("{e:?}"));
                report.end_reason = ReplayEndReason::Error;
                report.incomplete = true;
                runner.mark_market_incomplete("invalid simulation configuration");
                report.settlement = runner.paper_settlement_status();
                return report;
            }
        };
    report.interrupted |= cancel.load(std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = runner.begin_simulation() {
        report.error = Some(e);
    }
    let end = tails
        .values()
        .min()
        .and_then(|t| config.progress_limit(*t).ok())
        .map(|end| {
            options
                .end_time_ms
                .map_or(end, |requested| requested.min(end))
        });
    if end.zip(runner.now_ms()).is_some_and(|(end, now)| end < now) {
        report.error = Some("evaluation end precedes runner clock".into());
    }
    if report.error.is_none() && !report.interrupted {
        let mut records = records.peekable();
        while let Some(item) = records.next() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                report.interrupted = true;
                break;
            }
            let item = match item {
                Ok(item) => item,
                Err(error) => {
                    report.error = Some(error.to_string());
                    break;
                }
            };
            let (source, record) = item.parts();
            let received = (record.received_at_micros / 1000) as i64;
            if end
                .and_then(|t| t.checked_add(config.lookahead_ms))
                .is_some_and(|through| received > through)
            {
                break;
            }
            let id = InputId {
                session_id: record.session_id.clone(),
                sequence: record.sequence,
            };
            report.last_input = Some(id.clone());
            match &record.payload {
                CapturePayload::Connected { subscriptions, .. } => {
                    let subscriptions = subscriptions
                        .iter()
                        .cloned()
                        .collect::<std::collections::BTreeSet<_>>();
                    let candidates = report
                        .gaps
                        .iter_mut()
                        .filter(|g| {
                            g.source_index == source
                                && g.end.is_none()
                                && !subscriptions.is_empty()
                                && g.subscriptions == subscriptions
                        })
                        .collect::<Vec<_>>();
                    if candidates.len() == 1 {
                        candidates.into_iter().next().unwrap().end = Some(id.clone());
                    }
                }
                CapturePayload::Disconnected { reason } => {
                    driver.mark_incomplete(format!("source {source} disconnected: {reason}"));
                    if !options.recovery {
                        runner.mark_market_incomplete(reason);
                    }
                    report.gaps.push(ReplayGap {
                        source_index: source,
                        connection_id: record.connection_id.clone(),
                        reason: reason.clone(),
                        subscriptions: match validation
                            .sources
                            .get(&source)
                            .and_then(|s| s.subscriptions.get(&record.connection_id))
                        {
                            Some(subscriptions) => subscriptions.clone(),
                            None => {
                                report.error = Some(
                                    "compiled input does not match preflight subscriptions".into(),
                                );
                                break;
                            }
                        },
                        start: id.clone(),
                        end: None,
                    });
                    if !options.recovery {
                        report.end_reason = ReplayEndReason::Disconnected;
                    }
                }
                CapturePayload::Message { .. } => {}
            }
            let admitted = if report.end_reason == ReplayEndReason::Disconnected {
                Ok(())
            } else {
                let precomputed = match &item {
                    SimulationRecord::Block { block, index } => {
                        (block.apply)(block, *index, &mut driver)
                    }
                    _ => compiled(&mut driver),
                };
                precomputed.unwrap_or(Ok(()))
            };
            report.records += 1;
            if let Err(e) = admitted {
                report.error = Some(e);
                break;
            }
            if report.end_reason == ReplayEndReason::Disconnected {
                break;
            }
            // 同msの全入力を登録してから境界を進める。
            if records.peek().is_none_or(|item| {
                item.as_ref()
                    .is_ok_and(|r| r.received_at_micros() / 1000 > received as u64)
            }) {
                if let Err(e) = driver.advance_runtime(runner, received, end, cancel).await {
                    report.interrupted = cancel.load(std::sync::atomic::Ordering::Relaxed);
                    if !report.interrupted {
                        report.error = Some(e);
                    }
                    break;
                }
            }
        }
    }
    if report.error.is_none()
        && !report.interrupted
        && report.end_reason != ReplayEndReason::Disconnected
    {
        if let Some(end) = end {
            match end.checked_add(config.lookahead_ms) {
                Some(through) => {
                    if let Err(error) = driver
                        .advance_runtime(runner, through, Some(end), cancel)
                        .await
                    {
                        report.interrupted = cancel.load(std::sync::atomic::Ordering::Relaxed);
                        if !report.interrupted {
                            report.error = Some(error);
                        }
                    }
                }
                None => report.error = Some("simulation horizon overflow".into()),
            }
        }
    }
    if report.error.is_some() || report.interrupted {
        runner.mark_market_incomplete("simulation error or interruption");
    }
    if report.error.is_some() {
        report.end_reason = ReplayEndReason::Error;
    } else if report.interrupted {
        report.end_reason = ReplayEndReason::Interrupted;
    } else if report.end_reason != ReplayEndReason::Disconnected
        && options
            .end_time_ms
            .zip(end)
            .is_some_and(|(requested, end)| requested == end)
    {
        report.end_reason = ReplayEndReason::EndTime;
    }
    report.final_time_ms = runner.now_ms();
    report.pending_scheduled = runner.pending_scheduled();
    report.pending_handler = runner.handler_pending();
    report.pending_deliveries = runner.pending_delivery_count();
    report.simulation = Some(driver.report());
    report.settlement = runner.paper_settlement_status();
    report.incomplete = report.error.is_some()
        || report.interrupted
        || !report.gaps.is_empty()
        || report.pending_handler
        || report.pending_deliveries > 0
        || report.settlement.as_ref().is_some_and(|s| s.unsettled);
    runner.stop_pending_handler();
    runner.record_paper_settlement();
    if let Some(recorder) = runner.recorder() {
        recorder.record_lazy("replay_outcome", || {
            let mut value = serde_json::to_value(&report).unwrap();
            value["settlement"] = report
                .settlement
                .as_ref()
                .map(|s| s.recording_summary())
                .unwrap_or(Value::Null);
            value
        });
    }
    report
}

mod blocks;
pub use blocks::{
    BlockCompiler, BlockOptions, CompiledBlock, CompiledBlockCache, CompiledBlockReader,
    CompiledBlockStoreStats, SharedBlockResults, run_compiled_block_source,
    run_prefetched_compiled, run_shared_blocks, run_streaming_compiled, write_compiled_blocks,
};
