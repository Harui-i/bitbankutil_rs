//! 発注・取消だけを共有するPOSTワーカーの衝突モデル。
use super::model::{DeterministicRng, LatencyDistribution, WorkerPoolConfig};
use crate::paper_execution::PaperExecutionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerAcquire {
    pub(crate) slot: usize,
    pub(crate) worker_collision: bool,
    pub(crate) entry_ms: i64,
    pub(crate) predecessor_op_id: Option<u64>,
    pub(crate) handover_ms: Option<i64>,
}

/// 固定数のワーカースロットを表す。
/// 各スロットの最後の完了予定時刻と直近の操作IDだけを保持する。
#[derive(Debug, Clone)]
pub struct PostWorkerPool {
    worker_count: usize,
    handover: LatencyDistribution,
    busy_until: Vec<i64>,
    prev_busy_until: Vec<i64>,
    last_op_id: Vec<u64>,
}

impl PostWorkerPool {
    pub fn new(config: &WorkerPoolConfig) -> Self {
        let worker_count = config.worker_count.max(1);
        Self {
            worker_count,
            handover: config.handover.clone(),
            busy_until: vec![i64::MIN; worker_count],
            prev_busy_until: vec![i64::MIN; worker_count],
            last_op_id: vec![0; worker_count],
        }
    }

    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// 乱数からスロットを選び、使用中なら引き継ぎ時間だけ到着を遅らせる。
    pub(crate) fn acquire(
        &mut self,
        now_ms: i64,
        entry_ms: i64,
        rng: &mut DeterministicRng,
    ) -> Result<WorkerAcquire, PaperExecutionError> {
        let slot = rng.next_usize(self.worker_count);
        let busy_until = self.busy_until[slot];
        if busy_until > now_ms {
            let handover_ms = self.handover.sample(rng);
            let earliest = busy_until
                .checked_add(handover_ms)
                .ok_or(PaperExecutionError::InvalidClock)?;
            Ok(WorkerAcquire {
                slot,
                worker_collision: true,
                entry_ms: entry_ms.max(earliest),
                predecessor_op_id: (self.last_op_id[slot] != 0).then_some(self.last_op_id[slot]),
                handover_ms: Some(handover_ms),
            })
        } else {
            Ok(WorkerAcquire {
                slot,
                worker_collision: false,
                entry_ms,
                predecessor_op_id: None,
                handover_ms: None,
            })
        }
    }

    /// 実際の応答完了時刻でワーカーの使用予定を更新する。
    /// 完了時刻が後ろへ伸びる場合だけ予約を更新し、直前の予約を保持する。
    pub(crate) fn reserve(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if slot >= self.busy_until.len() {
            return;
        }
        let busy_until = self.busy_until[slot];
        if response_at_ms >= busy_until {
            self.prev_busy_until[slot] = busy_until;
            self.busy_until[slot] = response_at_ms;
            self.last_op_id[slot] = op_id;
        }
    }

    /// 早期に完了した取消がスロットの直近予約なら、直前の予約を残して解放時刻を前倒しする。
    pub(crate) fn shorten(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if self.last_op_id.get(slot).copied() == Some(op_id) && slot < self.busy_until.len() {
            let floor = self.prev_busy_until[slot].max(response_at_ms);
            self.busy_until[slot] = self.busy_until[slot].min(floor);
        }
    }

    /// 遅延実行で実際の完了が後ろへ伸びたとき、既存の予約と後続の依存を保って更新する。
    pub(crate) fn extend(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if slot >= self.busy_until.len() {
            return;
        }
        if self.last_op_id[slot] == op_id {
            self.busy_until[slot] = self.busy_until[slot].max(response_at_ms);
        } else if response_at_ms > self.busy_until[slot] {
            self.prev_busy_until[slot] = self.busy_until[slot];
            self.busy_until[slot] = response_at_ms;
            self.last_op_id[slot] = op_id;
        } else {
            self.prev_busy_until[slot] = self.prev_busy_until[slot].max(response_at_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_serializes_and_shorten_respects_latest_operation() {
        let config = WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(5),
        };
        let mut pool = PostWorkerPool::new(&config);
        let mut rng = DeterministicRng::new(1);
        let first = pool.acquire(0, 10, &mut rng).unwrap();
        assert!(!first.worker_collision);
        assert_eq!(first.entry_ms, 10);
        pool.reserve(first.slot, 1, 100);

        let second = pool.acquire(0, 10, &mut rng).unwrap();
        assert!(second.worker_collision);
        assert_eq!(second.entry_ms, 105);
        pool.reserve(second.slot, 2, 200);

        // 直近の予約が別操作なら前倒ししない。
        pool.shorten(second.slot, 1, 50);
        let third = pool.acquire(0, 10, &mut rng).unwrap();
        assert!(third.worker_collision);
        assert_eq!(third.entry_ms, 205);

        // 直近の予約なら直前の予約である100を残して前倒しする。
        pool.shorten(second.slot, 2, 50);
        let behind_predecessor = pool.acquire(50, 10, &mut rng).unwrap();
        assert!(behind_predecessor.worker_collision);
        assert_eq!(behind_predecessor.entry_ms, 105);
        let after_predecessor = pool.acquire(100, 10, &mut rng).unwrap();
        assert!(!after_predecessor.worker_collision);
        assert_eq!(after_predecessor.entry_ms, 10);

        // 先行予約が無い場合は自分の早期完了時刻まで前倒しできる。
        let mut solo = PostWorkerPool::new(&config);
        let cancel = solo.acquire(0, 100, &mut rng).unwrap();
        solo.reserve(cancel.slot, 10, 500);
        solo.shorten(cancel.slot, 10, 75);
        let after_solo = solo.acquire(75, 100, &mut rng).unwrap();
        assert!(!after_solo.worker_collision);
        assert_eq!(after_solo.entry_ms, 100);
    }

    #[test]
    fn acquire_reports_predecessor_and_handover_and_extend_tracks_dependencies() {
        let config = WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(5),
        };
        let mut pool = PostWorkerPool::new(&config);
        let mut rng = DeterministicRng::new(1);
        let first = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(first.predecessor_op_id, None);
        assert_eq!(first.handover_ms, None);
        pool.reserve(first.slot, 1, 100);

        let second = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(second.predecessor_op_id, Some(1));
        assert_eq!(second.handover_ms, Some(5));
        pool.reserve(second.slot, 2, 200);
        assert_eq!(pool.prev_busy_until[0], 100);
        assert_eq!(pool.busy_until[0], 200);

        // 直近の予約が別操作で、完了が既存予約以下なら前倒し短縮の下限だけを延ばす。
        pool.extend(0, 1, 130);
        assert_eq!(pool.last_op_id[0], 2);
        assert_eq!(pool.busy_until[0], 200);
        assert_eq!(pool.prev_busy_until[0], 130);
        pool.shorten(0, 2, 50);
        assert_eq!(pool.busy_until[0], 130);

        // 直近の予約自身の延長は上限を広げる。
        pool.extend(0, 2, 300);
        assert_eq!(pool.last_op_id[0], 2);
        assert_eq!(pool.busy_until[0], 300);

        // 別操作の延長が現在の予約を追い越す場合は直前予約を保存して入れ替える。
        pool.extend(0, 1, 400);
        assert_eq!(pool.last_op_id[0], 1);
        assert_eq!(pool.busy_until[0], 400);
        assert_eq!(pool.prev_busy_until[0], 300);
    }
}
