//! 発注・取消だけを共有するPOSTワーカーの衝突モデル。
use super::model::{DeterministicRng, LatencyDistribution, WorkerPoolConfig};
use crate::paper_execution::PaperExecutionError;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerAcquire {
    pub(crate) slot: usize,
    pub(crate) worker_collision: bool,
    pub(crate) entry_ms: i64,
    pub(crate) predecessor_op_id: Option<u64>,
    pub(crate) handover_ms: Option<i64>,
}

/// 固定数のワーカースロットを表す。
/// 各スロットで未完了の操作とその応答予定時刻を保持する。
#[derive(Debug, Clone)]
pub struct PostWorkerPool {
    worker_count: usize,
    handover: LatencyDistribution,
    in_flight: Vec<BTreeMap<u64, i64>>,
}

impl PostWorkerPool {
    pub fn new(config: &WorkerPoolConfig) -> Self {
        let worker_count = config.worker_count.max(1);
        Self {
            worker_count,
            handover: config.handover.clone(),
            in_flight: vec![BTreeMap::new(); worker_count],
        }
    }

    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// 乱数からスロットを選び、未完了の操作があれば引き継ぎ時間だけ到着を遅らせる。
    pub(crate) fn acquire(
        &mut self,
        now_ms: i64,
        entry_ms: i64,
        rng: &mut DeterministicRng,
    ) -> Result<WorkerAcquire, PaperExecutionError> {
        let slot = rng.next_usize(self.worker_count);
        let latest = self.in_flight[slot]
            .iter()
            .max_by_key(|(op_id, response_at)| (**response_at, **op_id))
            .map(|(&op_id, &response_at)| (op_id, response_at));
        if let Some((pred_id, busy_until)) = latest {
            let handover_ms = self.handover.sample(rng);
            let earliest = busy_until
                .max(now_ms)
                .checked_add(handover_ms)
                .ok_or(PaperExecutionError::InvalidClock)?;
            Ok(WorkerAcquire {
                slot,
                worker_collision: true,
                entry_ms: entry_ms.max(earliest),
                predecessor_op_id: Some(pred_id),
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

    /// 未完了操作として応答完了予定時刻を登録する。
    pub(crate) fn reserve(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if let Some(in_flight) = self.in_flight.get_mut(slot) {
            in_flight.insert(op_id, response_at_ms);
        }
    }

    /// 早期に完了した操作の応答完了予定時刻を前倒しする。
    pub(crate) fn shorten(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if let Some(in_flight) = self.in_flight.get_mut(slot)
            && let Some(expected) = in_flight.get_mut(&op_id)
        {
            *expected = (*expected).min(response_at_ms);
        }
    }

    /// 遅延実行で実際の完了が後ろへ伸びたとき、応答完了予定時刻を延長する。
    pub(crate) fn extend(&mut self, slot: usize, op_id: u64, response_at_ms: i64) {
        if let Some(in_flight) = self.in_flight.get_mut(slot)
            && let Some(expected) = in_flight.get_mut(&op_id)
        {
            *expected = (*expected).max(response_at_ms);
        }
    }

    /// 応答が完了した操作をスロットの未完了一覧から取り除く。
    pub(crate) fn complete(&mut self, slot: usize, op_id: u64) {
        if let Some(in_flight) = self.in_flight.get_mut(slot) {
            in_flight.remove(&op_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_serializes_uses_latest_operation_and_tracks_completion() {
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
        assert_eq!(second.entry_ms, 105);
        pool.reserve(second.slot, 2, 200);

        let third = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(third.predecessor_op_id, Some(2));
        assert_eq!(third.entry_ms, 205);

        // 直近の操作を前倒ししても、他の未完了操作は予約として残る。
        pool.shorten(second.slot, 2, 50);
        let behind_first = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(behind_first.predecessor_op_id, Some(1));
        assert_eq!(behind_first.entry_ms, 105);

        // 完了した操作だけを未完了一覧から外す。
        pool.complete(second.slot, 1);
        let behind_second = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(behind_second.predecessor_op_id, Some(2));
        assert_eq!(behind_second.entry_ms, 55);
        pool.complete(second.slot, 2);
        let free = pool.acquire(100, 10, &mut rng).unwrap();
        assert!(!free.worker_collision);
        assert_eq!(free.entry_ms, 10);
    }

    #[test]
    fn overdue_in_flight_operation_still_collides_with_now_floor() {
        let config = WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(5),
        };
        let mut pool = PostWorkerPool::new(&config);
        let mut rng = DeterministicRng::new(1);
        let first = pool.acquire(0, 10, &mut rng).unwrap();
        pool.reserve(first.slot, 10, 100);
        let overdue = pool.acquire(120, 10, &mut rng).unwrap();
        assert!(overdue.worker_collision);
        assert_eq!(overdue.predecessor_op_id, Some(10));
        assert_eq!(overdue.handover_ms, Some(5));
        assert_eq!(overdue.entry_ms, 125);
    }

    #[test]
    fn extend_and_shorten_update_only_the_target_operation() {
        let config = WorkerPoolConfig {
            worker_count: 1,
            handover: LatencyDistribution::fixed(5),
        };
        let mut pool = PostWorkerPool::new(&config);
        let mut rng = DeterministicRng::new(1);
        let first = pool.acquire(0, 10, &mut rng).unwrap();
        pool.reserve(first.slot, 1, 100);
        let second = pool.acquire(0, 10, &mut rng).unwrap();
        pool.reserve(second.slot, 2, 200);

        pool.extend(second.slot, 1, 400);
        assert_eq!(pool.in_flight[0][&1], 400);
        assert_eq!(pool.in_flight[0][&2], 200);
        let behind_extended = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(behind_extended.predecessor_op_id, Some(1));
        assert_eq!(behind_extended.entry_ms, 405);

        pool.extend(second.slot, 2, 500);
        assert_eq!(pool.in_flight[0][&2], 500);
        let behind_latest = pool.acquire(0, 10, &mut rng).unwrap();
        assert_eq!(behind_latest.predecessor_op_id, Some(2));
        assert_eq!(behind_latest.entry_ms, 505);

        pool.shorten(second.slot, 2, 100);
        assert_eq!(pool.in_flight[0][&2], 100);
        assert_eq!(pool.in_flight[0][&1], 400);
        pool.complete(second.slot, 1);
        let after_complete = pool.acquire(50, 10, &mut rng).unwrap();
        assert_eq!(after_complete.predecessor_op_id, Some(2));
        assert_eq!(after_complete.entry_ms, 105);
    }
}
