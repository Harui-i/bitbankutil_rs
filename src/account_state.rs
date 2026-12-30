//! Private Stream（[`UserEvent`]）と [`AccountSnapshot`] を組み合わせて、
//! 現在のオープン注文・注文詳細・残高・直近約定・同期状態をローカルにキャッシュするモジュール。
//!
//! live trading・paper trading・offline replay のすべてで共通の [`UserEvent`] を適用できる。

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};

use crate::{
    book_units::{Price, Quantity},
    order_domain::{BalanceSnapshot, OpenOrder, OrderId, OrderSide, OrderType},
    trading_venue::{AccountSnapshot, TradingVenue, TradingVenueError},
    user_event::{
        OrderStatus, UserEvent, UserOrderUpdate, UserStreamResyncReason, UserStreamStatus,
        UserTrade,
    },
};

/// [`AccountState`] の保持上限設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStateConfig {
    /// 保持する直近約定履歴（[`UserTrade`]）の最大件数。`0` の場合は保持しない。
    pub max_recent_trades: usize,
    /// 保持する直近の終端注文（全約定・取消済み [`UserOrderUpdate`]）の最大件数。
    /// [`UserEvent::OrderInvalidated`] で通知された注文 ID の保持件数もこの上限に従う。
    /// `0` の場合は保持しない。
    pub max_recent_closed_orders: usize,
    /// スナップショット同期中（in-flight）にバッファリングする対象ペアの注文イベントの最大件数。
    /// 上限を超えた場合、同期完了後に未同期扱いへ戻して再同期を促す。
    pub max_in_flight_events: usize,
}

impl Default for AccountStateConfig {
    fn default() -> Self {
        Self {
            max_recent_trades: 256,
            max_recent_closed_orders: 256,
            max_in_flight_events: 1024,
        }
    }
}

/// アカウント状態キャッシュの同期状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountSyncState {
    /// まだスナップショット同期が完了していない。
    Unsynced,
    /// スナップショット同期済みで、以降のイベントを欠落なく追従中。
    Synced,
    /// ストリームの再接続・イベント欠落・切断などにより、REST スナップショットとの再同期が必要。
    NeedsResync { reason: UserStreamResyncReason },
}

/// キャッシュが追跡しているオープン注文。
///
/// REST の [`AccountSnapshot`] と Private Stream の [`UserOrderUpdate`] の両方から更新される。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedOrder {
    /// 共通のオープン注文情報。
    pub order: OpenOrder,
    /// Private Stream（`OrderNew` / `OrderUpdated`）から得られた詳細情報。
    /// REST スナップショットのみから取り込んだ直後は `None`。
    pub detail: Option<UserOrderUpdate>,
}

impl TrackedOrder {
    pub fn order_id(&self) -> OrderId {
        self.order.order_id
    }

    pub fn pair(&self) -> &str {
        &self.order.pair
    }

    pub fn side(&self) -> OrderSide {
        self.order.side
    }

    pub fn order_type(&self) -> OrderType {
        self.order.order_type
    }

    pub fn remaining_amount(&self) -> Quantity {
        self.order.remaining_amount
    }

    pub fn price(&self) -> Option<Price> {
        self.order.price
    }

    pub fn post_only(&self) -> Option<bool> {
        self.order.post_only
    }

    pub fn status(&self) -> Option<OrderStatus> {
        self.detail.as_ref().map(|d| d.status)
    }

    pub fn executed_amount(&self) -> Option<Quantity> {
        self.detail.as_ref().map(|d| d.executed_amount)
    }

    pub fn average_price(&self) -> Option<Price> {
        self.detail.as_ref().map(|d| d.average_price)
    }

    pub fn to_open_order(&self) -> OpenOrder {
        self.order.clone()
    }
}

/// [`AccountState::begin_sync`] が発行する in-flight 同期トークン。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SyncToken(u64);

#[derive(Debug, Clone)]
struct InFlightSync {
    pair: String,
    order_events: Vec<InFlightOrderEvent>,
    updated_assets: BTreeSet<String>,
    resync_reason: Option<UserStreamResyncReason>,
    overflowed: bool,
}

#[derive(Debug, Clone)]
enum InFlightOrderEvent {
    Update(Vec<UserOrderUpdate>),
    Invalidate(Vec<OrderId>),
}

impl InFlightSync {
    fn new(pair: &str) -> Self {
        Self {
            pair: pair.to_owned(),
            order_events: Vec::new(),
            updated_assets: BTreeSet::new(),
            resync_reason: None,
            overflowed: false,
        }
    }

    /// 対象ペアのベース資産残高が同期中に更新されたか。
    ///
    /// クォート資産は複数ペアで共有されるため、ここでは競合として扱わない。
    fn base_balance_updated_for_pair(&self, pair: &str) -> bool {
        // ペア形式が不明ならすべての資産を対象とする。
        match pair.split_once('_') {
            Some((base, _)) => self.updated_assets.contains(base),
            None => !self.updated_assets.is_empty(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StreamConnection {
    NotStarted,
    Connected,
    Disconnected(UserStreamResyncReason),
    Terminated(UserStreamResyncReason),
}

/// Private Stream（[`UserEvent`]）と REST [`AccountSnapshot`] から構築されるローカル状態キャッシュ。
///
/// 純粋なデータ構造として単体利用でき、[`AccountStateHandle`] を介して
/// [`crate::bitbank_bot::BotRunner`] / [`crate::bitbank_bot::BotContext`] からも共有される。
#[derive(Debug, Clone)]
pub struct AccountState {
    config: AccountStateConfig,
    open_orders: BTreeMap<OrderId, TrackedOrder>,
    recent_closed_orders: VecDeque<UserOrderUpdate>,
    recent_invalidated_orders: VecDeque<OrderId>,
    recent_invalidated_order_ids: HashSet<OrderId>,
    balances: BTreeMap<String, BalanceSnapshot>,
    balances_needing_revalidation: BTreeSet<String>,
    recent_trades: VecDeque<UserTrade>,
    recent_trade_ids: HashSet<u64>,
    sync_state: AccountSyncState,
    stream_connection: StreamConnection,
    synced_pairs: BTreeSet<String>,
    last_synced_at_ms: Option<i64>,
    last_event_at_ms: Option<i64>,
    revision: u64,
    next_sync_token: u64,
    last_completed_sync_token: u64,
    active_syncs: BTreeMap<u64, InFlightSync>,
    active_balance_refresh: Option<BTreeSet<String>>,
}

impl Default for AccountState {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountState {
    /// 既定設定で空の [`AccountState`] を作成する。
    pub fn new() -> Self {
        Self::with_config(AccountStateConfig::default())
    }

    /// 指定設定で空の [`AccountState`] を作成する。
    pub fn with_config(config: AccountStateConfig) -> Self {
        Self {
            config,
            open_orders: BTreeMap::new(),
            recent_closed_orders: VecDeque::new(),
            recent_invalidated_orders: VecDeque::new(),
            recent_invalidated_order_ids: HashSet::new(),
            balances: BTreeMap::new(),
            balances_needing_revalidation: BTreeSet::new(),
            recent_trades: VecDeque::new(),
            recent_trade_ids: HashSet::new(),
            sync_state: AccountSyncState::Unsynced,
            stream_connection: StreamConnection::NotStarted,
            synced_pairs: BTreeSet::new(),
            last_synced_at_ms: None,
            last_event_at_ms: None,
            revision: 0,
            next_sync_token: 1,
            last_completed_sync_token: 0,
            active_syncs: BTreeMap::new(),
            active_balance_refresh: None,
        }
    }

    pub fn config(&self) -> &AccountStateConfig {
        &self.config
    }

    /// すべてのオープン注文を [`OpenOrder`] として返す。
    pub fn open_orders(&self) -> Vec<OpenOrder> {
        self.open_orders
            .values()
            .map(TrackedOrder::to_open_order)
            .collect()
    }

    /// 指定ペアのオープン注文を [`OpenOrder`] として返す。
    pub fn open_orders_for_pair(&self, pair: &str) -> Vec<OpenOrder> {
        self.open_orders
            .values()
            .filter(|o| o.order.pair == pair)
            .map(TrackedOrder::to_open_order)
            .collect()
    }

    /// 追跡中のすべてのオープン注文（詳細付き）のイテレータを返す。
    pub fn tracked_open_orders(&self) -> impl Iterator<Item = &TrackedOrder> {
        self.open_orders.values()
    }

    /// 指定ペアの追跡中オープン注文（詳細付き）を返す。
    pub fn tracked_open_orders_for_pair(&self, pair: &str) -> Vec<&TrackedOrder> {
        self.open_orders
            .values()
            .filter(|o| o.order.pair == pair)
            .collect()
    }

    /// 指定 `order_id` のオープン注文を返す。
    pub fn open_order(&self, order_id: OrderId) -> Option<&TrackedOrder> {
        self.open_orders.get(&order_id)
    }

    /// 直近の終端注文（全約定・取消済み）を古い順に返す。
    pub fn recent_closed_orders(&self) -> &VecDeque<UserOrderUpdate> {
        &self.recent_closed_orders
    }

    /// 指定 `order_id` の直近終端注文を返す。
    pub fn closed_order(&self, order_id: OrderId) -> Option<&UserOrderUpdate> {
        self.recent_closed_orders
            .iter()
            .rev()
            .find(|o| o.order_id == order_id)
    }

    /// 指定 `order_id` が [`UserEvent::OrderInvalidated`] で無効化されたと観測したかを返す。
    ///
    /// 詳細付きの終端イベント（[`UserEvent::OrderUpdated`] の `CANCELED_*` / `FULLY_FILLED`）
    /// が届かない場合でも、無効化を観測した ID を終端到達として照会できる。
    /// 保持件数は [`AccountStateConfig::max_recent_closed_orders`] に従い、上限を超えると
    /// 古い ID から忘れる。上限が `0` の場合は常に `false` を返す。
    pub fn is_order_invalidated(&self, order_id: OrderId) -> bool {
        self.recent_invalidated_order_ids.contains(&order_id)
    }

    /// 指定 `order_id` が終端へ到達したと観測したかを返す。
    ///
    /// 詳細付きの終端注文を [`Self::closed_order`] で保持しているか、
    /// [`Self::is_order_invalidated`] が `true` なら終端到達とみなす。
    /// 詳細付き終端イベントが届く前でも、無効化を観測した注文は `true` になる。
    pub fn is_order_terminated(&self, order_id: OrderId) -> bool {
        self.closed_order(order_id).is_some() || self.is_order_invalidated(order_id)
    }

    /// 指定通貨の残高を返す。
    pub fn balance(&self, asset: &str) -> Option<&BalanceSnapshot> {
        self.balances.get(asset)
    }

    /// 保持している全通貨の残高を返す。
    pub fn balances(&self) -> Vec<BalanceSnapshot> {
        self.balances.values().cloned().collect()
    }

    /// スナップショットとの鮮度順序を確認できず、残高の再確認が必要な資産一覧を返す。
    ///
    /// 共有クォート資産の `BalanceUpdated` が同期中に届いた場合など、ペアの同期状態を
    /// 保ったまま残高だけを再確認する必要がある資産が含まれる。
    pub fn balances_needing_revalidation(&self) -> &BTreeSet<String> {
        &self.balances_needing_revalidation
    }

    /// 直近の約定履歴を古い順に返す。
    pub fn recent_trades(&self) -> &VecDeque<UserTrade> {
        &self.recent_trades
    }

    /// 指定ペアの直近約定履歴を古い順に返す。
    pub fn recent_trades_for_pair(&self, pair: &str) -> Vec<&UserTrade> {
        self.recent_trades
            .iter()
            .filter(|t| t.pair == pair)
            .collect()
    }

    /// 現在の同期状態を返す。
    pub fn sync_state(&self) -> AccountSyncState {
        self.sync_state
    }

    /// スナップショット同期済みで欠落なく追従中かを返す。
    pub fn is_synced(&self) -> bool {
        matches!(self.sync_state, AccountSyncState::Synced)
    }

    /// 指定ペアが同期済みで、かつキャッシュ全体が欠落なく追従中かを返す。
    pub fn is_pair_synced(&self, pair: &str) -> bool {
        self.is_synced() && self.synced_pairs.contains(pair)
    }

    /// 初期同期が未完了、または欠落により再同期が必要かを返す。
    pub fn needs_resync(&self) -> bool {
        !self.is_synced()
    }

    /// 要再同期状態であればその理由を返す。
    pub fn resync_reason(&self) -> Option<UserStreamResyncReason> {
        match self.sync_state {
            AccountSyncState::NeedsResync { reason } => Some(reason),
            AccountSyncState::Unsynced | AccountSyncState::Synced => None,
        }
    }

    /// 同期済みペア一覧を返す。
    pub fn synced_pairs(&self) -> &BTreeSet<String> {
        &self.synced_pairs
    }

    /// ストリームが接続中かどうかを返す。
    pub fn stream_connected(&self) -> bool {
        matches!(self.stream_connection, StreamConnection::Connected)
    }

    /// Private Stream が自動復旧を打ち切った場合の停止理由を返す。
    pub fn stream_termination_reason(&self) -> Option<UserStreamResyncReason> {
        match self.stream_connection {
            StreamConnection::Terminated(reason) => Some(reason),
            _ => None,
        }
    }

    /// 最後にスナップショット同期した時刻（ミリ秒）。
    pub fn last_synced_at_ms(&self) -> Option<i64> {
        self.last_synced_at_ms
    }

    /// 最後にユーザーイベントを適用した時刻（ミリ秒）。
    pub fn last_event_at_ms(&self) -> Option<i64> {
        self.last_event_at_ms
    }

    /// 状態更新ごとに単調増加する世代カウンタ。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 現在のキャッシュ内容から指定ペアの [`AccountSnapshot`] を組み立てて返す。
    pub fn to_account_snapshot(&self, pair: &str) -> AccountSnapshot {
        AccountSnapshot {
            open_orders: self.open_orders_for_pair(pair),
            balances: self.balances(),
            query: None,
        }
    }

    /// 再同期が必要であることを手動で記録する。
    pub fn mark_needs_resync(&mut self, reason: UserStreamResyncReason) {
        self.sync_state = AccountSyncState::NeedsResync { reason };
        self.synced_pairs.clear();
        for in_flight in self.active_syncs.values_mut() {
            in_flight.resync_reason = Some(reason);
        }
        self.bump_revision();
    }

    /// [`UserEvent`] をキャッシュへ反映する。
    pub fn apply_user_event(&mut self, event: &UserEvent, received_at_ms: Option<i64>) {
        self.apply_user_event_inner(event, received_at_ms, true);
    }

    /// 指定ペアの [`AccountSnapshot`] をキャッシュへ反映する。
    ///
    /// 指定ペアのオープン注文はスナップショットの内容で置換し、他ペアのオープン注文は維持する。
    /// 残高はスナップショットの全通貨で置換する。
    /// ストリームの切断中は、適用後も要再同期状態を維持する。
    pub fn apply_snapshot(
        &mut self,
        pair: &str,
        snapshot: &AccountSnapshot,
        synced_at_ms: Option<i64>,
    ) {
        self.apply_snapshot_inner(pair, snapshot, synced_at_ms);
        self.balances_needing_revalidation.clear();
        self.mark_snapshot_applied(pair);
        self.bump_revision();
    }

    fn mark_snapshot_applied(&mut self, pair: &str) {
        if let StreamConnection::Disconnected(reason) | StreamConnection::Terminated(reason) =
            self.stream_connection
        {
            self.sync_state = AccountSyncState::NeedsResync { reason };
        } else {
            self.sync_state = AccountSyncState::Synced;
            self.synced_pairs.insert(pair.to_owned());
        }
    }

    /// 非同期スナップショット同期の開始を記録し、in-flight イベントのバッファリングを開始する。
    ///
    /// 同期完了時は [`Self::finish_sync`]、失敗・キャンセル時は [`Self::cancel_sync`] を呼ぶこと。
    pub fn begin_sync(&mut self, pair: &str) -> SyncToken {
        let token = SyncToken(self.next_sync_token);
        self.next_sync_token = self.next_sync_token.wrapping_add(1).max(1);
        self.active_syncs.insert(token.0, InFlightSync::new(pair));
        token
    }

    /// [`Self::begin_sync`] で開始したスナップショット同期を完了する。
    ///
    /// 対象ペアの注文イベントはスナップショット適用後に整合処理する。
    /// 対象ペアの注文またはベース資産残高が同期中に更新された場合は、
    /// スナップショットとの鮮度順序を保証できないため要再同期とする。
    /// 残高には REST の値を採用する。クォート資産など他のペアと共有する資産の残高だけが
    /// 同期中に更新された場合は、ペアの同期状態を失効させず、その資産を
    /// [`Self::balances_needing_revalidation`] に記録する。
    /// 同期中に更新された資産をベース資産として使う他のペアは要再同期とする。
    /// 接続状態や約定履歴は受信時の状態を維持する。
    pub fn finish_sync(
        &mut self,
        token: SyncToken,
        snapshot: &AccountSnapshot,
        synced_at_ms: Option<i64>,
    ) {
        let Some(in_flight) = self.active_syncs.remove(&token.0) else {
            return;
        };
        if token.0 < self.last_completed_sync_token {
            // より新しい同期が既に完了しているため、古いスナップショットで巻き戻さない。
            return;
        }
        self.last_completed_sync_token = token.0;

        let pair = in_flight.pair.as_str();
        self.apply_snapshot_inner(pair, snapshot, synced_at_ms);
        self.synced_pairs
            .retain(|synced_pair| !in_flight.base_balance_updated_for_pair(synced_pair));

        for event in &in_flight.order_events {
            match event {
                InFlightOrderEvent::Update(updates) => {
                    for update in updates {
                        self.apply_in_flight_order_update(update);
                    }
                }
                InFlightOrderEvent::Invalidate(order_ids) => {
                    for order_id in order_ids {
                        self.open_orders.remove(order_id);
                        self.record_invalidated_order(*order_id);
                    }
                }
            }
        }

        if let Some(reason) = self.stream_termination_reason().or(in_flight.resync_reason) {
            self.sync_state = AccountSyncState::NeedsResync { reason };
            self.synced_pairs.remove(pair);
        } else if in_flight.overflowed
            || in_flight.base_balance_updated_for_pair(pair)
            || !in_flight.order_events.is_empty()
        {
            self.sync_state = AccountSyncState::Unsynced;
            self.synced_pairs.remove(pair);
        } else {
            self.mark_snapshot_applied(pair);
        }
        self.balances_needing_revalidation = in_flight.updated_assets.clone();
        self.bump_revision();
    }

    /// [`Self::begin_sync`] で開始したスナップショット同期を中止し、バッファを解放する。
    pub fn cancel_sync(&mut self, token: SyncToken) {
        self.active_syncs.remove(&token.0);
    }

    #[cfg(test)]
    pub(crate) fn active_sync_count(&self) -> usize {
        self.active_syncs.len()
    }

    fn apply_snapshot_inner(
        &mut self,
        pair: &str,
        snapshot: &AccountSnapshot,
        synced_at_ms: Option<i64>,
    ) {
        let previous_pair_details: BTreeMap<OrderId, TrackedOrder> = self
            .open_orders
            .iter()
            .filter(|(_, tracked)| tracked.order.pair == pair)
            .map(|(id, tracked)| (*id, tracked.clone()))
            .collect();

        self.open_orders
            .retain(|_, tracked| tracked.order.pair != pair);

        for order in &snapshot.open_orders {
            let detail = previous_pair_details
                .get(&order.order_id)
                .filter(|prev| prev.order == *order)
                .and_then(|prev| prev.detail.clone());
            self.open_orders.insert(
                order.order_id,
                TrackedOrder {
                    order: order.clone(),
                    detail,
                },
            );
        }

        self.balances.clear();
        for balance in &snapshot.balances {
            self.balances.insert(balance.asset.clone(), balance.clone());
        }

        if let Some(ts) = synced_at_ms {
            self.last_synced_at_ms = Some(ts);
        }
    }

    fn begin_balance_refresh(&mut self) {
        self.active_balance_refresh = Some(BTreeSet::new());
    }

    fn finish_balance_refresh(&mut self, balances: &[BalanceSnapshot]) {
        let updated_assets = self.active_balance_refresh.take().unwrap_or_default();
        self.balances.clear();
        for balance in balances {
            self.balances.insert(balance.asset.clone(), balance.clone());
        }
        self.balances_needing_revalidation = updated_assets;
        self.bump_revision();
    }

    fn cancel_balance_refresh(&mut self) {
        self.active_balance_refresh = None;
    }

    fn apply_user_event_inner(
        &mut self,
        event: &UserEvent,
        received_at_ms: Option<i64>,
        record_in_flight: bool,
    ) {
        if record_in_flight {
            if !self.active_syncs.is_empty() {
                let max_in_flight = self.config.max_in_flight_events;
                for in_flight in self.active_syncs.values_mut() {
                    let pair = in_flight.pair.as_str();
                    let order_event = match event {
                        UserEvent::OrderNew(updates) | UserEvent::OrderUpdated(updates) => {
                            let relevant: Vec<_> = updates
                                .iter()
                                .filter(|update| update.pair == pair)
                                .cloned()
                                .collect();
                            (!relevant.is_empty()).then_some(InFlightOrderEvent::Update(relevant))
                        }
                        UserEvent::OrderInvalidated(ids) => {
                            // 通知にペアがないため、対象外と判明している注文だけ除外する。
                            let relevant: Vec<_> = ids
                                .iter()
                                .copied()
                                .filter(|id| {
                                    self.open_orders
                                        .get(id)
                                        .map(|tracked| tracked.order.pair.as_str())
                                        .or_else(|| {
                                            self.recent_closed_orders
                                                .iter()
                                                .rev()
                                                .find(|order| order.order_id == *id)
                                                .map(|order| order.pair.as_str())
                                        })
                                        .is_none_or(|known_pair| known_pair == pair)
                                })
                                .collect();
                            (!relevant.is_empty())
                                .then_some(InFlightOrderEvent::Invalidate(relevant))
                        }
                        UserEvent::BalanceUpdated(balances) => {
                            in_flight
                                .updated_assets
                                .extend(balances.iter().map(|balance| balance.asset.clone()));
                            None
                        }
                        UserEvent::StreamStatus(status) => {
                            if status.requires_resync() {
                                in_flight.resync_reason = status_reason(status);
                            }
                            None
                        }
                        UserEvent::Trade(_) => None,
                    };
                    if let Some(order_event) = order_event {
                        if in_flight.order_events.len() < max_in_flight {
                            in_flight.order_events.push(order_event);
                        } else {
                            in_flight.overflowed = true;
                        }
                    }
                }
            }
            if let UserEvent::BalanceUpdated(balances) = event
                && let Some(updated_assets) = self.active_balance_refresh.as_mut()
            {
                updated_assets.extend(balances.iter().map(|balance| balance.asset.clone()));
            }
        }

        match event {
            UserEvent::OrderNew(updates) | UserEvent::OrderUpdated(updates) => {
                for update in updates {
                    self.apply_order_update(update);
                }
            }
            UserEvent::OrderInvalidated(order_ids) => {
                for order_id in order_ids {
                    self.open_orders.remove(order_id);
                    self.record_invalidated_order(*order_id);
                }
            }
            UserEvent::Trade(trades) => {
                for trade in trades {
                    self.record_trade(trade);
                }
            }
            UserEvent::BalanceUpdated(balances) => {
                for balance in balances {
                    self.balances.insert(balance.asset.clone(), balance.clone());
                }
            }
            UserEvent::StreamStatus(status) => {
                self.apply_stream_status(status);
            }
        }

        if let Some(ts) = received_at_ms {
            self.last_event_at_ms = Some(ts);
        }
        self.bump_revision();
    }

    fn apply_order_update(&mut self, update: &UserOrderUpdate) {
        if update.status.is_terminal() {
            self.open_orders.remove(&update.order_id);
            self.record_closed_order(update);
            return;
        }
        if let Some(open) = update.to_open_order() {
            // 既に終端状態として観測済みの注文をオープンへ巻き戻さない。
            if self.closed_order(update.order_id).is_some()
                || self.is_order_invalidated(update.order_id)
            {
                return;
            }
            // 既存の最新詳細より約定済み数量が少ない古い更新は巻き戻さない。
            if let Some(existing) = self.open_orders.get(&update.order_id)
                && let Some(existing_detail) = &existing.detail
                && update.executed_amount < existing_detail.executed_amount
            {
                return;
            }
            self.open_orders.insert(
                update.order_id,
                TrackedOrder {
                    order: open,
                    detail: Some(update.clone()),
                },
            );
        } else {
            // オープン状態だが remaining_amount 欠落・非正で OpenOrder として表現できない更新。
            // 終端ではないため closed_order には記録せず、後続の有効なオープン更新を受け入れる。
            self.open_orders.remove(&update.order_id);
        }
    }

    fn apply_in_flight_order_update(&mut self, update: &UserOrderUpdate) {
        if let Some(open) = update.to_open_order()
            && let Some(existing) = self.open_orders.get(&update.order_id)
            && open.remaining_amount > existing.order.remaining_amount
        {
            // スナップショットより残数量が増える更新は、スナップショット採取前の古い通知なので無視する。
            return;
        }
        self.apply_order_update(update);
    }

    fn record_closed_order(&mut self, update: &UserOrderUpdate) {
        let max_len = self.config.max_recent_closed_orders;
        if max_len == 0 {
            return;
        }
        if let Some(pos) = self
            .recent_closed_orders
            .iter()
            .position(|o| o.order_id == update.order_id)
        {
            self.recent_closed_orders.remove(pos);
        }
        if self.recent_closed_orders.len() >= max_len {
            self.recent_closed_orders.pop_front();
        }
        self.recent_closed_orders.push_back(update.clone());
    }

    fn record_invalidated_order(&mut self, order_id: OrderId) {
        let max_len = self.config.max_recent_closed_orders;
        if max_len == 0 {
            return;
        }
        if let Some(pos) = self
            .recent_invalidated_orders
            .iter()
            .position(|id| *id == order_id)
        {
            self.recent_invalidated_orders.remove(pos);
        }
        if self.recent_invalidated_orders.len() >= max_len
            && let Some(evicted) = self.recent_invalidated_orders.pop_front()
        {
            self.recent_invalidated_order_ids.remove(&evicted);
        }
        self.recent_invalidated_orders.push_back(order_id);
        self.recent_invalidated_order_ids.insert(order_id);
    }

    fn record_trade(&mut self, trade: &UserTrade) {
        let max_len = self.config.max_recent_trades;
        if max_len == 0 {
            return;
        }
        if !self.recent_trade_ids.insert(trade.trade_id) {
            return;
        }
        if self.recent_trades.len() >= max_len
            && let Some(evicted) = self.recent_trades.pop_front()
        {
            self.recent_trade_ids.remove(&evicted.trade_id);
        }
        self.recent_trades.push_back(trade.clone());
    }

    fn apply_stream_status(&mut self, status: &UserStreamStatus) {
        match status {
            UserStreamStatus::Connected => {
                self.stream_connection = StreamConnection::Connected;
            }
            UserStreamStatus::Reconnected { reason } => {
                self.stream_connection = StreamConnection::Connected;
                self.sync_state = AccountSyncState::NeedsResync { reason: *reason };
                self.synced_pairs.clear();
            }
            UserStreamStatus::EventDropped { reason } => {
                self.sync_state = AccountSyncState::NeedsResync { reason: *reason };
                self.synced_pairs.clear();
            }
            UserStreamStatus::Disconnected { reason } => {
                self.stream_connection = StreamConnection::Disconnected(*reason);
                self.sync_state = AccountSyncState::NeedsResync { reason: *reason };
                self.synced_pairs.clear();
            }
            UserStreamStatus::Terminated { reason } => {
                self.stream_connection = StreamConnection::Terminated(*reason);
                self.sync_state = AccountSyncState::NeedsResync { reason: *reason };
                self.synced_pairs.clear();
            }
        }
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

fn status_reason(status: &UserStreamStatus) -> Option<UserStreamResyncReason> {
    match status {
        UserStreamStatus::Connected => None,
        UserStreamStatus::Reconnected { reason }
        | UserStreamStatus::EventDropped { reason }
        | UserStreamStatus::Disconnected { reason }
        | UserStreamStatus::Terminated { reason } => Some(*reason),
    }
}

/// スレッド間で共有可能な [`AccountState`] のハンドル。
///
/// `Clone` しても同じキャッシュ実体を参照する。
#[derive(Debug, Clone)]
pub struct AccountStateHandle {
    inner: Arc<RwLock<AccountState>>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    revisions: tokio::sync::watch::Sender<u64>,
}

impl Default for AccountStateHandle {
    fn default() -> Self {
        Self::new()
    }
}

struct SyncGuard {
    handle: AccountStateHandle,
    token: Option<SyncToken>,
}

struct BalanceRefreshGuard {
    handle: AccountStateHandle,
    active: bool,
}

impl BalanceRefreshGuard {
    fn start(handle: AccountStateHandle) -> Self {
        handle.write(|s| s.begin_balance_refresh());
        Self {
            handle,
            active: true,
        }
    }

    fn finish(mut self, balances: &[BalanceSnapshot]) {
        if self.active {
            self.handle.write(|s| s.finish_balance_refresh(balances));
            self.active = false;
        }
    }
}

impl Drop for BalanceRefreshGuard {
    fn drop(&mut self) {
        if self.active {
            self.handle.write(AccountState::cancel_balance_refresh);
        }
    }
}

impl SyncGuard {
    fn start(handle: AccountStateHandle, pair: &str) -> Self {
        let token = handle.write(|s| s.begin_sync(pair));
        Self {
            handle,
            token: Some(token),
        }
    }

    fn finish(mut self, snapshot: &AccountSnapshot, synced_at_ms: Option<i64>) {
        if let Some(token) = self.token.take() {
            self.handle
                .write(|s| s.finish_sync(token, snapshot, synced_at_ms));
        }
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.handle.write(|s| s.cancel_sync(token));
        }
    }
}

impl AccountStateHandle {
    pub fn new() -> Self {
        Self::with_config(AccountStateConfig::default())
    }

    pub fn with_config(config: AccountStateConfig) -> Self {
        Self {
            inner: Arc::new(RwLock::new(AccountState::with_config(config))),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            revisions: tokio::sync::watch::Sender::new(0),
        }
    }

    /// 読み取りロックを取得して任意の参照処理を実行する。
    pub fn read<R>(&self, f: impl FnOnce(&AccountState) -> R) -> R {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    fn write<R>(&self, f: impl FnOnce(&mut AccountState) -> R) -> R {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let previous = guard.revision();
        let result = f(&mut guard);
        let revision = guard.revision();
        if revision != previous {
            self.revisions.send_replace(revision);
        }
        result
    }

    /// 現在の [`AccountState`] のクローンを返す。
    pub fn snapshot(&self) -> AccountState {
        self.read(Clone::clone)
    }

    pub fn open_orders(&self, pair: &str) -> Vec<OpenOrder> {
        self.read(|s| s.open_orders_for_pair(pair))
    }

    pub fn all_open_orders(&self) -> Vec<OpenOrder> {
        self.read(AccountState::open_orders)
    }

    pub fn tracked_open_orders(&self, pair: &str) -> Vec<TrackedOrder> {
        self.read(|s| {
            s.tracked_open_orders_for_pair(pair)
                .into_iter()
                .cloned()
                .collect()
        })
    }

    pub fn open_order(&self, order_id: OrderId) -> Option<TrackedOrder> {
        self.read(|s| s.open_order(order_id).cloned())
    }

    pub fn closed_order(&self, order_id: OrderId) -> Option<UserOrderUpdate> {
        self.read(|s| s.closed_order(order_id).cloned())
    }

    /// 指定 `order_id` が [`UserEvent::OrderInvalidated`] で無効化されたと観測したかを返す。
    pub fn is_order_invalidated(&self, order_id: OrderId) -> bool {
        self.read(|s| s.is_order_invalidated(order_id))
    }

    /// 指定 `order_id` が終端へ到達したと観測したかを返す。
    pub fn is_order_terminated(&self, order_id: OrderId) -> bool {
        self.read(|s| s.is_order_terminated(order_id))
    }

    pub fn balance(&self, asset: &str) -> Option<BalanceSnapshot> {
        self.read(|s| s.balance(asset).cloned())
    }

    pub fn balances(&self) -> Vec<BalanceSnapshot> {
        self.read(AccountState::balances)
    }

    /// スナップショットとの鮮度順序を確認できず、残高の再確認が必要な資産一覧を返す。
    pub fn balances_needing_revalidation(&self) -> BTreeSet<String> {
        self.read(|s| s.balances_needing_revalidation.clone())
    }

    pub fn recent_trades(&self) -> Vec<UserTrade> {
        self.read(|s| s.recent_trades().iter().cloned().collect())
    }

    pub fn recent_trades_for_pair(&self, pair: &str) -> Vec<UserTrade> {
        self.read(|s| {
            s.recent_trades_for_pair(pair)
                .into_iter()
                .cloned()
                .collect()
        })
    }

    pub fn sync_state(&self) -> AccountSyncState {
        self.read(AccountState::sync_state)
    }

    pub fn is_synced(&self) -> bool {
        self.read(AccountState::is_synced)
    }

    pub fn is_pair_synced(&self, pair: &str) -> bool {
        self.read(|s| s.is_pair_synced(pair))
    }

    pub fn needs_resync(&self) -> bool {
        self.read(AccountState::needs_resync)
    }

    pub fn stream_connected(&self) -> bool {
        self.read(AccountState::stream_connected)
    }

    /// Private Stream が自動復旧を打ち切った場合の停止理由を返す。
    pub fn stream_termination_reason(&self) -> Option<UserStreamResyncReason> {
        self.read(AccountState::stream_termination_reason)
    }

    pub fn revision(&self) -> u64 {
        self.read(AccountState::revision)
    }

    /// 現在のリビジョンを購読し、その後の更新を `changed().await` で待つ。
    ///
    /// 複数の更新は最新のリビジョンに集約される。状態を読む前に
    /// `borrow_and_update()` の値をコピーし、借用を解放すること。
    pub fn subscribe_revision(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revisions.subscribe()
    }

    pub fn to_account_snapshot(&self, pair: &str) -> AccountSnapshot {
        self.read(|s| s.to_account_snapshot(pair))
    }

    /// 接続状態と、指定ペアの同期済みスナップショットを同じ読み取りロックで取得する。
    ///
    /// スナップショットがない場合、接続中なら再同期を試行できる。
    /// 切断中は REST の取得結果を直接使うなどのフォールバックが必要になる。
    pub fn synced_account_snapshot(&self, pair: &str) -> (bool, Option<AccountSnapshot>) {
        self.read(|state| {
            (
                state.stream_connected(),
                state
                    .is_pair_synced(pair)
                    .then(|| state.to_account_snapshot(pair)),
            )
        })
    }

    /// [`UserEvent`] をキャッシュへ適用する。
    pub fn apply_user_event(&self, event: &UserEvent, received_at_ms: Option<i64>) {
        self.write(|s| s.apply_user_event(event, received_at_ms));
    }

    /// 取得済みの [`AccountSnapshot`] をキャッシュへ直接適用する。
    pub fn apply_snapshot(
        &self,
        pair: &str,
        snapshot: &AccountSnapshot,
        synced_at_ms: Option<i64>,
    ) {
        self.write(|s| s.apply_snapshot(pair, snapshot, synced_at_ms));
    }

    /// 再同期が必要であることを手動でマークする。
    pub fn mark_needs_resync(&self, reason: UserStreamResyncReason) {
        self.write(|s| s.mark_needs_resync(reason));
    }

    /// [`TradingVenue::account_snapshot_for_sync`] を呼び出して指定ペアを同期する。
    ///
    /// 同一ハンドルに対する並行同期は直列化され、古いスナップショットによる後勝ち上書きを防ぐ。
    /// 同期リクエスト中（in-flight）に届いた [`UserEvent`] はスナップショット適用後に整合処理される。
    pub async fn sync<V: TradingVenue>(
        &self,
        venue: &V,
        pair: &str,
    ) -> Result<AccountSnapshot, TradingVenueError> {
        let _lock = self.sync_lock.lock().await;
        self.sync_locked(venue, pair).await
    }

    async fn sync_locked<V: TradingVenue>(
        &self,
        venue: &V,
        pair: &str,
    ) -> Result<AccountSnapshot, TradingVenueError> {
        let mut guard = None;
        let snapshot = venue
            .account_snapshot_for_sync(pair, || guard = Some(SyncGuard::start(self.clone(), pair)))
            .await?;
        let guard = guard.ok_or(TradingVenueError::Unavailable)?;
        let synced_at_ms = venue
            .current_time_ms()
            .unwrap_or_else(|| crate::execution_recording::timestamp_ms() as i64);
        guard.finish(&snapshot, Some(synced_at_ms));
        Ok(snapshot)
    }

    /// 複数ペアを順番に同期する。
    pub async fn sync_pairs<V: TradingVenue>(
        &self,
        venue: &V,
        pairs: &[String],
    ) -> Result<(), TradingVenueError> {
        for pair in pairs {
            self.sync(venue, pair).await?;
        }
        Ok(())
    }

    /// 指定ペアが未同期または要再同期の場合のみ [`Self::sync`] を実行する。
    ///
    /// 同期を実行した場合は `Ok(true)`、既に同期済みでスキップした場合は `Ok(false)` を返す。
    pub async fn ensure_synced<V: TradingVenue>(
        &self,
        venue: &V,
        pair: &str,
    ) -> Result<bool, TradingVenueError> {
        if self.is_pair_synced(pair) {
            return Ok(false);
        }
        let _lock = self.sync_lock.lock().await;
        if self.is_pair_synced(pair) {
            return Ok(false);
        }
        self.sync_locked(venue, pair).await?;
        Ok(true)
    }

    /// [`TradingVenue::balances`] だけを呼び出して残高キャッシュを最新化する。
    ///
    /// スナップショット照会を行わず、注文キャッシュとペアの同期状態は変更しない。
    /// 要求中に届いた `BalanceUpdated` の資産は、応答との鮮度順序を確認できないため
    /// [`Self::balances_needing_revalidation`] に残る。
    pub async fn refresh_balances<V: TradingVenue>(
        &self,
        venue: &V,
    ) -> Result<Vec<BalanceSnapshot>, TradingVenueError> {
        let _lock = self.sync_lock.lock().await;
        let guard = BalanceRefreshGuard::start(self.clone());
        let balances = venue.balances().await?;
        guard.finish(&balances);
        Ok(balances)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        book_units::literal,
        trading_venue::{PlacedOrder, PlacementRequest, TradingVenueFuture},
        user_event::TradeLiquidity,
    };

    fn sample_order_update(
        id: u64,
        pair: &str,
        status: OrderStatus,
        remaining: Option<&str>,
        executed: &str,
    ) -> UserOrderUpdate {
        UserOrderUpdate {
            order_id: OrderId(id),
            pair: pair.to_owned(),
            side: OrderSide::Buy,
            order_type: OrderType::Limit,
            status,
            start_amount: Some(literal("0.2")),
            remaining_amount: remaining.map(literal),
            executed_amount: literal(executed),
            price: Some(literal("5000000")),
            average_price: if executed == "0" {
                literal("0")
            } else {
                literal("5000000")
            },
            trigger_price: None,
            post_only: Some(true),
            user_cancelable: status.is_open(),
            ordered_at: 1_710_000_000_000,
            executed_at: (executed != "0").then_some(1_710_000_001_000),
            canceled_at: matches!(
                status,
                OrderStatus::CanceledUnfilled | OrderStatus::CanceledPartiallyFilled
            )
            .then_some(1_710_000_002_000),
            expire_at: None,
            triggered_at: None,
        }
    }

    fn sample_balance(asset: &str, free: &str, locked: &str, onhand: &str) -> BalanceSnapshot {
        BalanceSnapshot {
            asset: asset.to_owned(),
            free_amount: literal(free),
            locked_amount: literal(locked),
            onhand_amount: literal(onhand),
        }
    }

    fn sample_trade(trade_id: u64, order_id: u64, pair: &str) -> UserTrade {
        UserTrade {
            trade_id,
            order_id: OrderId(order_id),
            pair: pair.to_owned(),
            side: OrderSide::Buy,
            order_type: OrderType::Limit,
            amount: literal("0.1"),
            price: literal("5000000"),
            liquidity: TradeLiquidity::Maker,
            fee_amount_base: literal("0"),
            fee_amount_quote: literal("-100"),
            executed_at: 1_710_000_001_000,
        }
    }

    #[test]
    fn tracks_order_lifecycle_invalidation_balances_and_trades() {
        let mut state = AccountState::with_config(AccountStateConfig {
            max_recent_trades: 2,
            max_recent_closed_orders: 2,
            max_in_flight_events: 16,
        });

        // OrderNew -> open
        state.apply_user_event(
            &UserEvent::OrderNew(vec![
                sample_order_update(1, "btc_jpy", OrderStatus::Unfilled, Some("0.2"), "0"),
                sample_order_update(2, "btc_jpy", OrderStatus::Unfilled, Some("0.2"), "0"),
            ]),
            Some(100),
        );
        assert_eq!(state.open_orders_for_pair("btc_jpy").len(), 2);
        assert_eq!(
            state.open_order(OrderId(1)).unwrap().status(),
            Some(OrderStatus::Unfilled)
        );

        // Partial fill -> stays open with updated remaining & executed
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::PartiallyFilled,
                Some("0.1"),
                "0.1",
            )]),
            Some(200),
        );
        let tracked = state.open_order(OrderId(1)).unwrap();
        assert_eq!(tracked.remaining_amount(), literal("0.1"));
        assert_eq!(tracked.executed_amount(), Some(literal("0.1")));
        assert_eq!(tracked.status(), Some(OrderStatus::PartiallyFilled));

        // Stale update with smaller executed_amount is ignored
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(210),
        );
        assert_eq!(
            state.open_order(OrderId(1)).unwrap().remaining_amount(),
            literal("0.1")
        );

        // Full fill -> removed from open_orders, stored in recent_closed_orders
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::FullyFilled,
                Some("0"),
                "0.2",
            )]),
            Some(300),
        );
        assert!(state.open_order(OrderId(1)).is_none());
        assert_eq!(
            state.closed_order(OrderId(1)).unwrap().status,
            OrderStatus::FullyFilled
        );

        // Terminal order cannot be reopened by a stale event
        state.apply_user_event(
            &UserEvent::OrderNew(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(310),
        );
        assert!(state.open_order(OrderId(1)).is_none());

        // OrderInvalidated removes open order
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(2)]), Some(400));
        assert!(state.open_orders().is_empty());

        // BalanceUpdated upserts balances
        state.apply_user_event(
            &UserEvent::BalanceUpdated(vec![
                sample_balance("jpy", "500000", "0", "500000"),
                sample_balance("btc", "0.2", "0", "0.2"),
            ]),
            Some(500),
        );
        assert_eq!(state.balance("jpy").unwrap().free_amount, literal("500000"));
        assert_eq!(state.balance("btc").unwrap().onhand_amount, literal("0.2"));

        // Trades deduplicate by trade_id and enforce max_recent_trades
        state.apply_user_event(
            &UserEvent::Trade(vec![
                sample_trade(10, 1, "btc_jpy"),
                sample_trade(10, 1, "btc_jpy"),
                sample_trade(11, 1, "btc_jpy"),
                sample_trade(12, 1, "eth_jpy"),
            ]),
            Some(600),
        );
        let trade_ids: Vec<u64> = state.recent_trades().iter().map(|t| t.trade_id).collect();
        assert_eq!(trade_ids, vec![11, 12]);
        assert_eq!(state.recent_trades_for_pair("btc_jpy").len(), 1);
    }

    #[test]
    fn order_invalidation_is_queryable_and_blocks_stale_open_updates() {
        let mut state = AccountState::new();
        state.apply_user_event(
            &UserEvent::OrderNew(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(100),
        );
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(1)]), Some(200));

        assert!(state.open_order(OrderId(1)).is_none());
        assert!(state.closed_order(OrderId(1)).is_none());
        assert!(state.is_order_invalidated(OrderId(1)));
        assert!(state.is_order_terminated(OrderId(1)));

        // 遅着したオープン通知で無効化済みの注文を復活させない。
        state.apply_user_event(
            &UserEvent::OrderNew(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(300),
        );
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(310),
        );
        assert!(state.open_order(OrderId(1)).is_none());

        // 後から詳細付きの終端通知が届けば closed_order に記録する。
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                1,
                "btc_jpy",
                OrderStatus::CanceledUnfilled,
                Some("0.2"),
                "0",
            )]),
            Some(320),
        );
        assert_eq!(
            state.closed_order(OrderId(1)).unwrap().status,
            OrderStatus::CanceledUnfilled
        );
        assert!(state.is_order_terminated(OrderId(1)));
    }

    #[test]
    fn handle_exposes_invalidation_and_termination_queries() {
        let handle = AccountStateHandle::new();
        handle.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(2)]), Some(100));
        assert!(handle.closed_order(OrderId(2)).is_none());
        assert!(handle.is_order_invalidated(OrderId(2)));
        assert!(handle.is_order_terminated(OrderId(2)));
        assert!(!handle.is_order_invalidated(OrderId(3)));
        assert!(!handle.is_order_terminated(OrderId(3)));
    }

    #[test]
    fn invalidated_order_ids_are_bounded_by_recent_closed_order_limit() {
        let mut state = AccountState::with_config(AccountStateConfig {
            max_recent_closed_orders: 2,
            ..AccountStateConfig::default()
        });
        state.apply_user_event(
            &UserEvent::OrderInvalidated(vec![OrderId(1), OrderId(2), OrderId(3)]),
            Some(100),
        );
        assert!(!state.is_order_invalidated(OrderId(1)));
        assert!(state.is_order_invalidated(OrderId(2)));
        assert!(state.is_order_invalidated(OrderId(3)));

        // 同じ ID の再通知では件数を増やさず、直近として更新する。
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(2)]), Some(200));
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(4)]), Some(300));
        assert!(!state.is_order_invalidated(OrderId(3)));
        assert!(state.is_order_invalidated(OrderId(2)));
        assert!(state.is_order_invalidated(OrderId(4)));

        let mut disabled = AccountState::with_config(AccountStateConfig {
            max_recent_closed_orders: 0,
            ..AccountStateConfig::default()
        });
        disabled.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(1)]), None);
        assert!(!disabled.is_order_invalidated(OrderId(1)));
    }

    #[test]
    fn finish_sync_records_in_flight_invalidation_after_snapshot() {
        let mut state = AccountState::new();
        let token = state.begin_sync("btc_jpy");
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(5)]), Some(10));
        let snapshot = AccountSnapshot {
            open_orders: vec![
                sample_order_update(5, "btc_jpy", OrderStatus::Unfilled, Some("0.2"), "0")
                    .to_open_order()
                    .unwrap(),
            ],
            balances: vec![],
            query: None,
        };
        state.finish_sync(token, &snapshot, Some(20));

        assert!(state.open_order(OrderId(5)).is_none());
        assert!(state.is_order_invalidated(OrderId(5)));
        assert!(state.is_order_terminated(OrderId(5)));
    }

    #[test]
    fn tracks_stream_status_and_multi_pair_snapshots() {
        let mut state = AccountState::new();
        assert!(state.needs_resync());
        assert!(!state.stream_connected());

        state.apply_user_event(
            &UserEvent::StreamStatus(UserStreamStatus::Connected),
            Some(10),
        );
        assert!(state.stream_connected());
        assert_eq!(state.sync_state(), AccountSyncState::Unsynced);

        let btc_snap = AccountSnapshot {
            open_orders: vec![
                sample_order_update(1, "btc_jpy", OrderStatus::Unfilled, Some("0.1"), "0")
                    .to_open_order()
                    .unwrap(),
            ],
            balances: vec![sample_balance("jpy", "100000", "50000", "150000")],
            query: None,
        };
        state.apply_snapshot("btc_jpy", &btc_snap, Some(20));
        assert!(state.is_synced());
        assert!(state.is_pair_synced("btc_jpy"));
        assert!(!state.is_pair_synced("eth_jpy"));

        // Syncing eth_jpy keeps btc_jpy open orders intact
        let eth_snap = AccountSnapshot {
            open_orders: vec![
                sample_order_update(2, "eth_jpy", OrderStatus::Unfilled, Some("1"), "0")
                    .to_open_order()
                    .unwrap(),
            ],
            balances: vec![sample_balance("jpy", "90000", "60000", "150000")],
            query: None,
        };
        state.apply_snapshot("eth_jpy", &eth_snap, Some(30));
        assert!(state.is_pair_synced("btc_jpy"));
        assert!(state.is_pair_synced("eth_jpy"));
        assert_eq!(state.open_orders().len(), 2);
        assert_eq!(state.balance("jpy").unwrap().free_amount, literal("90000"));

        // Reconnected marks NeedsResync and clears synced_pairs
        state.apply_user_event(
            &UserEvent::StreamStatus(UserStreamStatus::Reconnected {
                reason: UserStreamResyncReason::TransportError,
            }),
            Some(40),
        );
        assert!(state.stream_connected());
        assert_eq!(
            state.sync_state(),
            AccountSyncState::NeedsResync {
                reason: UserStreamResyncReason::TransportError
            }
        );
        assert!(!state.is_pair_synced("btc_jpy"));

        let started_before_disconnect = state.begin_sync("btc_jpy");
        state.apply_user_event(
            &UserEvent::StreamStatus(UserStreamStatus::Disconnected {
                reason: UserStreamResyncReason::StreamClosed,
            }),
            Some(50),
        );
        assert!(!state.stream_connected());
        assert_eq!(
            state.resync_reason(),
            Some(UserStreamResyncReason::StreamClosed)
        );

        state.finish_sync(started_before_disconnect, &btc_snap, Some(60));
        assert!(!state.is_pair_synced("btc_jpy"));

        let started_while_disconnected = state.begin_sync("btc_jpy");
        state.finish_sync(started_while_disconnected, &btc_snap, Some(70));
        assert!(!state.is_pair_synced("btc_jpy"));
    }

    #[test]
    fn unrelated_notifications_do_not_restart_pair_sync() {
        let mut state = AccountState::with_config(AccountStateConfig {
            max_in_flight_events: 1,
            ..AccountStateConfig::default()
        });
        let snapshot = AccountSnapshot {
            open_orders: vec![],
            balances: vec![],
            query: None,
        };
        let order = sample_order_update(42, "trx_jpy", OrderStatus::Unfilled, Some("1"), "0");
        let token = state.begin_sync("eth_jpy");
        state.apply_user_event(&UserEvent::OrderNew(vec![order.clone()]), Some(10));
        state.apply_user_event(&UserEvent::OrderUpdated(vec![order]), Some(20));
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(42)]), Some(30));
        state.apply_user_event(
            &UserEvent::BalanceUpdated(vec![sample_balance("trx", "1", "0", "1")]),
            Some(40),
        );
        state.finish_sync(token, &snapshot, Some(50));
        assert!(state.is_pair_synced("eth_jpy"));
        assert!(state.open_order(OrderId(42)).is_none());

        for (asset, expected_synced) in [("eth", false), ("jpy", true)] {
            let token = state.begin_sync("eth_jpy");
            state.apply_user_event(
                &UserEvent::BalanceUpdated(vec![sample_balance(asset, "1", "0", "1")]),
                None,
            );
            state.finish_sync(token, &snapshot, None);
            assert_eq!(state.is_pair_synced("eth_jpy"), expected_synced, "{asset}");
        }
        assert!(state.balances_needing_revalidation().contains("jpy"));

        let order = sample_order_update(43, "eth_jpy", OrderStatus::Unfilled, Some("1"), "0");
        let token = state.begin_sync("eth_jpy");
        state.apply_user_event(&UserEvent::OrderInvalidated(vec![OrderId(43)]), None);
        let snapshot = AccountSnapshot {
            open_orders: vec![order.to_open_order().unwrap()],
            ..snapshot
        };
        state.finish_sync(token, &snapshot, None);
        assert!(!state.is_pair_synced("eth_jpy"));
        assert!(state.open_order(OrderId(43)).is_none());
    }

    #[test]
    fn shared_quote_balance_update_keeps_pair_sync_and_marks_balance_for_revalidation() {
        let mut state = AccountState::new();
        let snapshot = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("jpy", "1000", "0", "1000")],
            query: None,
        };
        state.apply_snapshot("btc_jpy", &snapshot, None);
        assert!(state.is_pair_synced("btc_jpy"));

        // 別ペア（btc_jpy）の取引による共有クォート資産の残高通知だけが eth_jpy 同期中に届く。
        let token = state.begin_sync("eth_jpy");
        state.apply_user_event(
            &UserEvent::BalanceUpdated(vec![sample_balance("jpy", "900", "100", "1000")]),
            None,
        );
        state.finish_sync(token, &snapshot, None);

        assert_eq!(state.sync_state(), AccountSyncState::Synced);
        assert!(state.is_pair_synced("eth_jpy"));
        assert!(state.is_pair_synced("btc_jpy"));
        assert_eq!(
            state.balances_needing_revalidation(),
            &BTreeSet::from(["jpy".to_owned()])
        );
        // スナップショット適用時は REST の値を採用し、鮮度は要再確認として別管理する。
        assert_eq!(state.balance("jpy").unwrap().free_amount, literal("1000"));

        // 競合のない再同期では REST の残高が確定する。
        let token = state.begin_sync("eth_jpy");
        state.finish_sync(token, &snapshot, None);
        assert!(state.is_pair_synced("eth_jpy"));
        assert!(state.balances_needing_revalidation().is_empty());
    }

    #[test]
    fn balance_replacement_invalidates_other_pairs_using_the_updated_asset() {
        let mut state = AccountState::new();
        let snapshot = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("btc", "1", "0", "1")],
            query: None,
        };
        state.apply_snapshot("btc_jpy", &snapshot, None);
        state.apply_snapshot("trx_jpy", &snapshot, None);
        assert!(state.is_pair_synced("btc_jpy"));

        let token = state.begin_sync("eth_jpy");
        state.apply_user_event(
            &UserEvent::BalanceUpdated(vec![sample_balance("btc", "2", "0", "2")]),
            None,
        );
        state.finish_sync(token, &snapshot, None);

        assert!(state.is_pair_synced("eth_jpy"));
        assert!(state.is_pair_synced("trx_jpy"));
        assert!(!state.is_pair_synced("btc_jpy"));
    }

    #[test]
    fn reconciles_in_flight_events_without_rolling_back_newer_snapshot() {
        let mut state = AccountState::new();

        // In-flight Trade only (no order/balance mutation) allows transition to Synced
        let clean_token = state.begin_sync("btc_jpy");
        state.apply_user_event(
            &UserEvent::Trade(vec![sample_trade(50, 1, "btc_jpy")]),
            Some(100),
        );
        let clean_snapshot = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("jpy", "500000", "0", "500000")],
            query: None,
        };
        state.finish_sync(clean_token, &clean_snapshot, Some(105));
        assert!(state.is_pair_synced("btc_jpy"));
        assert_eq!(state.recent_trades().len(), 1);

        // Stale in-flight OrderNew (remaining 1.0) and BalanceUpdated must not roll back
        // a newer REST snapshot (remaining 0.5, jpy free 450000), and freshness cannot be proven
        // so sync_state stays Unsynced (needs_resync() == true).
        let token = state.begin_sync("btc_jpy");
        state.apply_user_event(
            &UserEvent::OrderNew(vec![sample_order_update(
                99,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("1.0"),
                "0",
            )]),
            Some(110),
        );
        state.apply_user_event(
            &UserEvent::BalanceUpdated(vec![sample_balance("jpy", "400000", "100000", "500000")]),
            Some(120),
        );

        let newer_snapshot = AccountSnapshot {
            open_orders: vec![
                sample_order_update(
                    99,
                    "btc_jpy",
                    OrderStatus::PartiallyFilled,
                    Some("0.5"),
                    "0.5",
                )
                .to_open_order()
                .unwrap(),
            ],
            balances: vec![sample_balance("jpy", "450000", "50000", "500000")],
            query: None,
        };
        state.finish_sync(token, &newer_snapshot, Some(130));

        assert_eq!(state.sync_state(), AccountSyncState::Unsynced);
        assert!(state.needs_resync());
        assert!(!state.is_pair_synced("btc_jpy"));
        assert_eq!(
            state.open_order(OrderId(99)).unwrap().remaining_amount(),
            literal("0.5")
        );
        assert_eq!(state.balance("jpy").unwrap().free_amount, literal("450000"));
        assert_eq!(state.active_sync_count(), 0);

        // If EventDropped happens during sync, finish_sync keeps NeedsResync
        let token2 = state.begin_sync("btc_jpy");
        state.apply_user_event(
            &UserEvent::StreamStatus(UserStreamStatus::EventDropped {
                reason: UserStreamResyncReason::DecodeFailed,
            }),
            Some(200),
        );
        state.finish_sync(token2, &newer_snapshot, Some(210));
        assert_eq!(
            state.sync_state(),
            AccountSyncState::NeedsResync {
                reason: UserStreamResyncReason::DecodeFailed
            }
        );
        assert!(!state.is_pair_synced("btc_jpy"));
    }

    #[test]
    fn non_terminal_order_without_remaining_amount_does_not_create_closed_tombstone() {
        let mut state = AccountState::new();

        // Open status but missing remaining_amount -> not representable as OpenOrder,
        // must NOT be recorded in recent_closed_orders.
        state.apply_user_event(
            &UserEvent::OrderNew(vec![sample_order_update(
                77,
                "btc_jpy",
                OrderStatus::Unfilled,
                None,
                "0",
            )]),
            Some(100),
        );
        assert!(state.open_order(OrderId(77)).is_none());
        assert!(state.closed_order(OrderId(77)).is_none());

        // Subsequent valid open update for the same order_id must be accepted.
        state.apply_user_event(
            &UserEvent::OrderUpdated(vec![sample_order_update(
                77,
                "btc_jpy",
                OrderStatus::Unfilled,
                Some("0.2"),
                "0",
            )]),
            Some(110),
        );
        assert_eq!(
            state.open_order(OrderId(77)).unwrap().remaining_amount(),
            literal("0.2")
        );
    }

    #[tokio::test]
    async fn handle_sync_cancels_in_flight_guard_when_dropped() {
        #[derive(Clone)]
        struct PendingVenue(Arc<tokio::sync::Notify>);

        impl TradingVenue for PendingVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                Box::pin(std::future::pending())
            }

            fn account_snapshot_for_sync<'a>(
                &'a self,
                pair: &'a str,
                begin_sync: impl FnOnce() + Send + 'a,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                Box::pin(async move {
                    self.0.notified().await;
                    begin_sync();
                    self.account_snapshot(pair).await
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

        let handle = AccountStateHandle::new();
        let venue = PendingVenue(Arc::new(tokio::sync::Notify::new()));
        {
            let mut fut = Box::pin(handle.sync(&venue, "btc_jpy"));
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert_eq!(handle.read(AccountState::active_sync_count), 0);
            venue.0.notify_one();
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert_eq!(handle.read(AccountState::active_sync_count), 1);
        }
        // Dropping the pending future cancels the sync token
        assert_eq!(handle.read(AccountState::active_sync_count), 0);
    }

    #[tokio::test]
    async fn overlapping_syncs_are_serialized_and_superseded_token_is_ignored() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::sync::{Mutex, Notify};

        // 1. Low-level AccountState ignores superseded older token completions
        let mut state = AccountState::new();
        let older = state.begin_sync("btc_jpy");
        let newer = state.begin_sync("btc_jpy");
        let newer_snap = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("jpy", "900", "0", "900")],
            query: None,
        };
        let older_snap = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("jpy", "100", "0", "100")],
            query: None,
        };
        state.finish_sync(newer, &newer_snap, Some(200));
        state.finish_sync(older, &older_snap, Some(100));
        assert_eq!(state.balance("jpy").unwrap().free_amount, literal("900"));
        assert!(state.is_pair_synced("btc_jpy"));

        // 2. AccountStateHandle serializes concurrent sync/ensure_synced calls
        #[derive(Clone)]
        struct GatedVenue {
            calls: Arc<AtomicUsize>,
            started: Arc<Notify>,
            release: Arc<Notify>,
            snapshots: Arc<Mutex<Vec<AccountSnapshot>>>,
        }

        impl TradingVenue for GatedVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                let started = self.started.clone();
                let release = self.release.clone();
                let snapshots = self.snapshots.clone();
                Box::pin(async move {
                    if idx == 0 {
                        started.notify_one();
                        release.notified().await;
                    }
                    Ok(snapshots.lock().await.remove(0))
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

        let venue = GatedVenue {
            calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            snapshots: Arc::new(Mutex::new(vec![newer_snap])),
        };
        let handle = AccountStateHandle::new();

        let h1 = handle.clone();
        let v1 = venue.clone();
        let t1 = tokio::spawn(async move { h1.sync(&v1, "btc_jpy").await });
        venue.started.notified().await;

        // Second caller calling ensure_synced waits for t1 and skips redundant REST call
        let h2 = handle.clone();
        let v2 = venue.clone();
        let t2 = tokio::spawn(async move { h2.ensure_synced(&v2, "btc_jpy").await });
        tokio::task::yield_now().await;
        assert_eq!(venue.calls.load(Ordering::SeqCst), 1);

        venue.release.notify_one();
        t1.await.unwrap().unwrap();
        let ran_second = t2.await.unwrap().unwrap();
        assert!(!ran_second);
        assert_eq!(venue.calls.load(Ordering::SeqCst), 1);
        assert!(handle.is_pair_synced("btc_jpy"));
    }

    #[tokio::test]
    async fn handle_refreshes_stale_balances_with_one_balance_query() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct QuoteConflictVenue {
            handle: AccountStateHandle,
            snapshot_calls: Arc<AtomicUsize>,
            balance_calls: Arc<AtomicUsize>,
        }

        impl TradingVenue for QuoteConflictVenue {
            fn account_snapshot<'a>(
                &'a self,
                _pair: &'a str,
            ) -> TradingVenueFuture<'a, AccountSnapshot> {
                self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
                let handle = self.handle.clone();
                Box::pin(async move {
                    handle.apply_user_event(
                        &UserEvent::BalanceUpdated(vec![sample_balance(
                            "jpy", "900", "100", "1000",
                        )]),
                        None,
                    );
                    Ok(AccountSnapshot {
                        open_orders: vec![],
                        balances: vec![
                            sample_balance("jpy", "1000", "0", "1000"),
                            sample_balance("eth", "1", "0", "1"),
                        ],
                        query: None,
                    })
                })
            }

            fn balances(&self) -> TradingVenueFuture<'_, Vec<BalanceSnapshot>> {
                self.balance_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(vec![
                        sample_balance("jpy", "700", "300", "1000"),
                        sample_balance("eth", "1", "0", "1"),
                    ])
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

        let handle = AccountStateHandle::new();
        let snapshot = AccountSnapshot {
            open_orders: vec![],
            balances: vec![sample_balance("jpy", "1000", "0", "1000")],
            query: None,
        };
        handle.apply_snapshot("btc_jpy", &snapshot, None);

        let venue = QuoteConflictVenue {
            handle: handle.clone(),
            snapshot_calls: Arc::new(AtomicUsize::new(0)),
            balance_calls: Arc::new(AtomicUsize::new(0)),
        };
        handle.sync(&venue, "eth_jpy").await.unwrap();

        assert!(handle.is_pair_synced("btc_jpy"));
        assert!(handle.is_pair_synced("eth_jpy"));
        assert_eq!(
            handle.balances_needing_revalidation(),
            BTreeSet::from(["jpy".to_owned()])
        );
        assert_eq!(handle.balance("jpy").unwrap().free_amount, literal("1000"));
        assert_eq!(venue.snapshot_calls.load(Ordering::SeqCst), 1);
        assert_eq!(venue.balance_calls.load(Ordering::SeqCst), 0);

        let balances = handle.refresh_balances(&venue).await.unwrap();
        assert_eq!(balances.len(), 2);
        assert_eq!(handle.balance("jpy").unwrap().free_amount, literal("700"));
        assert!(handle.balances_needing_revalidation().is_empty());
        assert_eq!(venue.snapshot_calls.load(Ordering::SeqCst), 1);
        assert_eq!(venue.balance_calls.load(Ordering::SeqCst), 1);
        assert!(handle.is_pair_synced("btc_jpy"));
        assert!(handle.is_pair_synced("eth_jpy"));
    }
}
