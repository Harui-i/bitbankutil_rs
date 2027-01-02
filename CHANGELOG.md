# 変更履歴

## 0.18.1

### 修正

- `BitbankPrivateStream` で認証エラー（HTTP 401/403）やリトライ可能な一時エラーにより切断（`Disconnected`）した後の再購読で、直前のカーソル（`timetoken` / `tr`）を引き継がず `tt=0` のハンドシェイクで接続回復を確認するようにしました。未配信イベントがない場合でも PubNub のロングポーリング期限（約300秒）を待たずに `Reconnected` が通知され、`AccountState` の回復と自動 REST 再同期が速やかに進みます。
- 再接続時は直前の受信位置を引き継がないため、切断・再接続中の通知を取りこぼす場合があります。ローカルで残高や注文を管理する場合は、従来どおり REST API（`BitbankBotBuilder::with_auto_account_sync()` など）で照合してください。

## 0.18.0

### 互換性に影響する変更

- paper trading / backtest の遅延設定 `PaperLatencyConfig` が分布モデルに対応しました。`PaperOperationLatency` の `entry_ms` / `response_ms` は `entry` / `response`（`LatencyDistribution`）に、`PaperLatencyConfig::notification_ms` は `notification`（`LatencyDistribution`）になりました。固定遅延を維持する場合は `PaperOperationLatency::fixed(entry_ms, response_ms)` と `LatencyDistribution::fixed(ms)` を使用してください。
- `PaperLatencyConfig::cancellation` の型が `PaperCancellationLatency` になり、`PaperLatencyConfig` に `seed`・`minute_stall`・`post_worker_pool` が追加されました。既存の `PaperOperationLatency` は `PaperCancellationLatency::from` で変換でき、未指定のフィールドは `..Default::default()` で補えます。
- 遅延設定型は `Copy` / `Eq` を実装しなくなり、`PaperSettlementStatus` は `Eq` を実装しなくなりました。所有権が必要な場合は `clone()`、同値比較には `PartialEq` を使用してください。
- paper 実行記録の `paper_latency_model` は新しい `PaperLatencyConfig` 形式で保存され、`paper_operation_requested` / `paper_operation_effective` には `entry_delay_ms`・`response_delay_ms`・`stalled`・`worker_collision`・`fast_empty` が追加されました。旧形式の記録を読む・比較する処理は新しい形式に合わせてください。

### 追加

- `LatencyDistribution`（`Fixed` / `Normal` / `ShiftedLogNormal` / `Mixture`）、`WeightedLatencyDistribution`、`DeterministicRng`、`PaperCancellationLatency`、`MinuteStallWindow`、`MinuteStallModel`、`AdaptiveMinuteStallConfig`、`WorkerPoolConfig`、`DepthStallEstimator`、`PostWorkerPool`、`apply_minute_stall` を追加しました。`PaperLatencyConfig::validate` と `PaperLatencyConfig::bitbank_spot_realistic(seed)` プリセットも利用できます。
- `PaperLatencyConfig` の `minute_stall` で毎分の定期ストール、`post_worker_pool` で発注・取消が共有するワーカーの衝突、`cancellation.fast_empty` で取消可能な注文が残っていない場合の早期応答を再現できます。`DepthStallEstimator` は差分板更新の間隔からストール窓をオンラインで推定します。
- `MarketDepthSnapshot::is_diff()` を追加しました。差分更新（`depth_diff`）から作成した板かどうかを返します。

### 変更

- paper trading / backtest の遅延・ストール・ワーカー衝突は、`seed` と操作種別ごとの独立した乱数ストリームから決定的に生成します。同じ `seed` と同じ入力列からは同じ遅延列を再現でき、照会を追加しても発注・取消の乱数列は変化しません。
- paper trading / backtest は差分板の更新間隔から毎分ストールを推定し、`PaperTradingVenue` と `OwnedPaperExecution` で共通の遅延モデルを使用します。

## 0.17.0

### 追加

- `TradingVenue::open_orders(pair)` を追加しました。指定ペアのアクティブ注文だけを `Vec<OpenOrder>` として返します。live trading では `GET /user/spot/active_orders` の 1 GET のみを使用し、残高照会（`GET /user/assets`）は発行しません。paper trading と backtest では注文一覧照会用の遅延で内部状態を採取します。実行記録には `open_orders` 操作として保存されます。対応しない venue の既定実装は `TradingVenueError::Unavailable` を返します。
- `AccountState::is_order_invalidated()` と `AccountState::is_order_terminated()`、および `AccountStateHandle` の同名メソッドを追加しました。`UserEvent::OrderInvalidated` の受信後に、注文が無効化・終端到達したかを照会できます。

### 修正

- Private Stream の `UserEvent::OrderInvalidated` で通知された注文 ID を記録し、詳細付きの終端通知（`CANCELED_*` / `FULLY_FILLED`）が届かない場合でも終端到達を確認できるようにしました。スナップショット同期中の `OrderInvalidated` も同期完了時に適用して記録します。保持件数は `AccountStateConfig::max_recent_closed_orders` に従い、上限を超えると古い ID から忘れます（`0` の場合は保持しません）。
- `OrderInvalidated` 後に遅着した `OrderNew` や非終端の `OrderUpdated` で、無効化済みの注文がオープン注文へ復活しないようにしました。後から詳細付きの終端通知が届いた場合は `closed_order()` に記録されます。

## 0.16.0

### 互換性に影響する変更

- スナップショット同期中に共有クォート資産の `BalanceUpdated` だけが届いた場合、対象ペアの同期状態を失効させず、その資産を `balances_needing_revalidation()` に記録するようになりました。クォート資産の残高を厳密に確認する必要がある場合は、`balances_needing_revalidation()` を確認し、`refresh_balances()` で残高だけを再確認するか、対象ペアを再同期してください。

### 追加

- `AccountState::balances_needing_revalidation()` と `AccountStateHandle::balances_needing_revalidation()` を追加しました。スナップショットとの鮮度順序を確認できず、残高の再確認が必要な資産一覧を返します。
- `AccountStateHandle::refresh_balances()` を追加しました。`TradingVenue::balances()` だけを呼び出して残高キャッシュを更新し、注文キャッシュとペアの同期状態は変更しません。要求中に届いた `BalanceUpdated` の資産は再確認待ちとして残ります。

### 修正

- 共有クォート資産の `BalanceUpdated` がスナップショット同期中に届いても、対象ペアの注文・ベース資産の同期状態を失効させないようにしました。REST スナップショットの残高を採用しつつ、鮮度を確認できない資産を再確認待ちとして記録します。
- 自動口座同期のバックオフ再試行で、待機中に別経路の `ensure_synced()` で同期済みになったペアの `account_snapshot` を再取得しないようにしました。

## 0.15.0

### 追加

- `TradingVenue::private_stream_credentials()` を追加しました。Private Stream の認証情報取得を venue 経由で行いたいラッパーは、このメソッドで予算を確保して内側の venue に委譲できます。対応しない venue の既定実装は `TradingVenueError::Unavailable` を返します。
- `PrivateStreamSource::with_trading_venue()` を追加しました。`BitbankTradingVenue::bitbank_private_stream_source()` が返す source の認証取得を、指定した venue の `TradingVenue::private_stream_credentials()` 経由に切り替えられます。
- `BitbankPrivateApiClient::without_http_retries()` を追加しました。取得・取消・出金照会を含むすべての Private API 操作を、1 操作につき HTTP 要求 1 回に固定できます。

### 変更

- `BitbankPrivateApiClient::new()` で HTTP 再試行回数を明示的に 1 に設定し、依存 crate の既定値に依存しないようにしました。

### 修正

- 自動口座同期が一過性のエラーや曖昧な in-flight イベントで未同期のまま終了した場合、Private Stream 接続中は待機時間を延ばしながら再試行するようにしました。live では 1 秒、2 秒、4 秒…（上限 30 秒）で再試行し、切断・終了を検知すると待機を打ち切ります。replay では追加の再試行を最大 3 回に限定します。再接続や欠落通知で同期済みペアが失効した場合は、待機をやり直さずに失効したペアから再同期します。
- 口座同期の失敗ログに `action=retry_later` と `retry_delay_ms` を追加しました。

## 0.14.0

### 互換性に影響する変更

- 口座スナップショットの同期を直接管理する場合は、`AccountState::begin_sync(pair)` で対象ペアを指定し、`finish_sync(token, &snapshot, synced_at_ms)` からペア引数を外してください。
- `UserStreamStatus` に `Terminated { reason }` を追加しました。網羅的な `match` では、一時切断を表す `Disconnected` と、自動復旧を打ち切ったことを表す `Terminated` をそれぞれ処理してください。

### 追加

- `AccountStateHandle::subscribe_revision()` で、口座キャッシュの更新を非同期に待てます。
- `BitbankPrivateApiClient::with_post_order_timeout()` で、新規発注の HTTP タイムアウトを個別に設定できます。この設定は同じクライアントを使う `BitbankTradingVenue::place_order` にも適用します。
- `TradingVenue::balances()` で口座全体の残高を照会できます。live trading では `GET /user/assets` だけを使用し、paper trading と backtest では残高照会用の遅延を再現します。照会は `ExecutionRecorder` に記録されます。
- Private Stream の停止理由は `stream_termination_reason()`、購読タスクの終了は `BitbankBotRuntime::is_private_stream_finished()` で確認できます。
- レート制限などで送信前に待つ独自 venue は、`TradingVenue::account_snapshot_for_sync()` を実装し、最初の REST 照会の直前に同期中の通知の記録を開始できます。

### 変更

- 同梱の `Cargo.lock` で、yank 済みの `serde`、`serde_core`、`serde_derive` 1.0.229 を 1.0.230 に更新しました。

### 修正

- 市場イベントの入力バッファが満杯で戦略ハンドラが待機している間も、Private Stream の受信と口座キャッシュの更新を続けます。戦略への未配送通知は件数制限なしで保持します。
- Private Stream のトークンが拒否された場合、最大 3 回まで再取得します。致命的なエラーで停止すると口座キャッシュを要再同期とし、停止理由を通知します。
- スナップショット同期中の注文イベントを対象ペアごとに照合します。同期中に残高が変わった資産を使う他のペアも要再同期にします。

## 0.13.0

### 互換性に影響する変更

- `TradingVenue::cancel_orders` と `PaperExecutionEngine::cancel_orders` が `CancelOrdersResult` を返すようになりました。独自の `TradingVenue` 実装では戻り値の型を更新し、取消結果を `orders` に格納してください。live では取引所が報告したステータス、paper では受け付けた取消の確定待ちを返します。
- `BitbankPrivateApiClient::post_cancel_orders` のエラー型が `CancelOrdersError` になりました。エラーを処理する呼び出し側は `InvalidCount` と `Bitbank` に対応してください。注文 ID が 1〜30 件の範囲外の場合は、リクエストを送らずエラーを返します。

### 追加

- `BitbankBotBuilder::with_auto_account_sync_pairs()` で、自動口座同期の対象を公開 WebSocket の購読ペアと独立して指定できます。公開購読が空でも指定したペアを同期できます。

### 修正

- Private Stream の再試行前に口座キャッシュを無効化し、同期中に欠落の可能性が生じた場合は再同期を求めます。
- 注文プランナーは一括取消を最大 30 件ずつに分け、新規注文は一度だけ送信します。
- paper trading は不完全な板や不正な板を無効化し、新規注文を拒否します。既存注文などの約定判定に必要な板情報が失われた場合は、約定確定も停止します。
- リアルタイムの paper trading は、換算後の取引所時刻が受信時刻より最大 100 ms 先の入力を受け付けます。元の時刻と配送順を保ち、発生時刻まで戦略への配送を待ちます。バックテストでは受信時刻を超える入力を拒否します。

## 0.12.0

### 追加

- `account_state` モジュールを追加しました。Private Stream の通知から未約定注文、直近の終了注文・約定、残高を追跡し、ボットや戦略の `account_state()` から参照できます。`AccountStateConfig` で履歴と同期中のイベントの保持上限を設定できます。
- `with_auto_account_sync()` で、起動時と再同期が必要になったときの口座スナップショット取得を有効にできます。自動同期は既定で無効です。同期中に届いた通知はスナップショットと照合します。

## 0.11.0

### 互換性に影響する変更

- 公開 REST API が返す `BitbankHandleError` などの型は `crypto-botters-bitbank 0.9` の型になりました。利用側でこれらの型を明示的に参照する場合は、直接依存の `crypto-botters-bitbank` も `0.9` 系に揃えてください。

### 変更

- HTTP クライアントを `reqwest 0.13.5`、圧縮ライブラリを `zstd 0.14.5` に更新しました。
- 間接依存を更新し、`Cargo.lock` の `pin-project-lite` を yank 済みの `0.2.17` から修正版の `0.2.19` に更新しました。

## 0.10.0

### 互換性に影響する変更

- `BotEvent` に `User`、`MarketEvent` に `MarketModeUnavailable` と `TradeStreamIncomplete`、`BitbankInboundMessage` に `DepthGap`、`MarketModeGap`、`TradeGap` を追加しました。これらの型を網羅する `match` には、新しいバリアントの処理を追加してください。

### 追加

- live trading・paper trading・backtest の戦略で、現物の注文・約定・残高を共通の `BotEvent::User` として受け取れます。通知は既定で無効です。ボットでは `BitbankBotBuilder::with_user_events()`、backtest では `PaperTradingVenue::with_user_events()` または `OwnedPaperExecution::with_user_events()` で有効にしてください。
- `bitbank/private` の収録ログを元の受信時刻順に再生できます。live trading で `UserEvent::StreamStatus::requires_resync()` が真になる状態通知を受け取った場合は、REST API で口座状態を照合してください。

### 修正

- Bitbank の公開 WebSocket の受信順を板の復元まで維持します。板通知が欠落した場合は次の完全板から復元し、取引モード通知が欠落した場合は次の通知までモードを未確定にします。公開約定が欠落した場合は、該当ペアの paper trading の約定確定を停止します。
- Private Stream のトークン再取得時に一時的な障害が起きた場合は再試行します。

## 0.9.0

### 互換性に影響する変更

- 現物の取引所ステータスを取得する呼び出しを `BitbankPrivateApiClient::get_status` から `BitbankPublicApiClient::get_status` に移してください。API キーは不要になりました。
- 未実装だった `post_orders_info` は、通貨ペアと注文 ID のスライスを受け取る非同期メソッドになりました。
- `BitbankGetOrderResponse` に `triggered_at` と `canceled_at` を追加しました。この型を構造体リテラルで生成する場合は両フィールドを指定してください。

### 追加

- API キーなしで、現物の取引所ステータスと取引ペアの設定を取得できます。
- 入金履歴、未反映入金、入金の送付元の照会と、送付元の個別・一括登録に対応しました。
- 出金先の照会、出金申請、出金履歴の照会に対応しました。
- 同じ通貨ペアの複数注文を ID で一括照会できます。注文照会レスポンスに発動・取消時刻が含まれる場合は取得できます。
- 信用取引の口座状態、証拠金、新規建ての余力、建玉を照会できます。
- `BitbankPrivateStream` で PubNub を購読し、残高・注文・約定・入出金・信用取引の通知を受信できます。通信断後は直前の受信位置から再試行し、トークンが拒否された場合は再取得します。

### 変更

- `get_channel_and_token` が返す購読情報は、`Debug` 出力とレスポンス診断ログから秘匿されます。

## 0.8.0

### 互換性に影響する変更

- `run_replay` と `run_replay_with_options` に事前検査済みの `StreamingReplayMetadata` が必要になりました。カスタムイベント型には `Clone + Sync`、入力イテレーターとカスタムデコーダーには `Send + 'static` が必要です。シミュレーションを伴わない受信順の検査には `run_capture_replay` 系の API を追加しました。

### 追加

- コンパイル済みリプレイブロックを zstd 圧縮でディスクに保存し、入力の再デコードや市場イベントの再変換を省いて再利用できるようにしました。複数の戦略や設定で同じブロックを共有できます。

### 変更

- シミュレーションのリプレイ処理をコンパイル済みブロックに統一しました。ストリーミング実行は事前検査後に原本を再読込し、ブロックを逐次コンパイルします。一時 JSONL ファイルの書き出しを廃止しました。
- READMEの冒頭にcrates.ioとdocs.rsへのリンク付きバッジを追加しました。

## 0.7.1

### 変更

- paper tradingで、約定の割り当てがない場合の残高・注文の複製と、確定対象がない場合の口座スナップショット取得を省略しました。記録プロファイルの参照もロックなしで行います。
- コンパイル済みリプレイの市場イベントを実行間で共有し、複製を減らしました。
- `MarketDepthSnapshot::levels`を末尾からも走査できるようにしました。

## 0.7.0

### 追加

- `RecordingProfile::Replay`を追加しました。注文の受付・取消待ち・取消完了の`paper_event`を省略し、リプレイでの記録負荷を軽減できます。約定と最終会計の記録は維持します。
- 1つの`CompiledReplay`を共有して、並列数の上限付きで複数ケースを実行する例を追加しました。逐次・プロセス分割・共有並列を比較するベンチと、結果の一致・失敗・不完全終了・キャンセルのテストも追加しました。

### 破壊的変更・移行

- 公開enum `RecordingProfile`に`Replay` variantが追加されました。網羅的な`match`を使う場合は、新しいvariantの処理を追加してください。既定の記録profileは`Financial`のままです。

## 0.6.1

### 追加

- 新規注文・単一取消・まとめ取消のログに取引所時刻とローカル要求開始／応答完了時刻を追加し、paper tradingのレイテンシ校正手順を文書化しました。

## 0.6.0

### 修正

- `Price`を小数8桁のi128へ拡張し、111111111111円など従来の上限を超える価格を含む板も正確に保持できるようにしました。金額・手数料計算のオーバーフロー検査は維持しています。

### 破壊的変更・移行

- `Price::from_units`の引数と`Price::units`の戻り値はi64からi128になりました。利用側で内部整数をi64として扱っている場合はi128へ変更してください。

## 0.3.0

### 変更

- `crypto-botters-bitbank`を0.8.0に更新し、従来`ApiError`になっていた公式エラーコード25件を意味に応じたエラー型で返すようにしました。回復・再試行の方針は変更していません。
- その他の依存関係を更新しました。

### 破壊的変更・移行

- 公開APIが返す`BitbankHandleError`にvariantが追加されました。この型を網羅する`match`には、新しいvariantの処理またはフォールバックを追加してください。
- 利用側でも`crypto-botters-bitbank`を直接依存に指定している場合は、0.8系に揃えてください。
