//! 板差分の更新間隔から毎分のAPIストール窓を推定する。
use super::model::{AdaptiveMinuteStallConfig, DeterministicRng, MinuteStallWindow};

const MINUTE_MS: i64 = 60_000;
const INTERVAL_WINDOW: usize = 1024;
const MODAL_WINDOW_MS: i64 = 2_000;
const BIN_MS: i64 = 100;
const BIN_COUNT: usize = 600;
const MODAL_BIN_WIDTH: usize = (MODAL_WINDOW_MS / BIN_MS) as usize;

pub(crate) const STALL_STREAM_TAG: u64 = 0x5354_414C_4C;

/// 板差分の更新間隔を観測し、毎分のストール窓を適応的に推定する。
#[derive(Debug, Clone)]
pub struct DepthStallEstimator {
    config: AdaptiveMinuteStallConfig,
    saw_diff: bool,
    prev_ts: Option<i64>,
    intervals: std::collections::VecDeque<i64>,
    sorted_intervals: Vec<i64>,
    samples: std::collections::VecDeque<(i64, i64)>,
    estimated_window: Option<MinuteStallWindow>,
}

impl Default for DepthStallEstimator {
    fn default() -> Self {
        Self::new(AdaptiveMinuteStallConfig::default())
    }
}

impl DepthStallEstimator {
    /// 設定済みの推定器を作る。`config` は検証済みである前提。
    pub fn new(config: AdaptiveMinuteStallConfig) -> Self {
        Self {
            config,
            saw_diff: false,
            prev_ts: None,
            intervals: std::collections::VecDeque::with_capacity(INTERVAL_WINDOW),
            sorted_intervals: Vec::with_capacity(INTERVAL_WINDOW),
            samples: std::collections::VecDeque::new(),
            estimated_window: None,
        }
    }

    fn baseline_delta(&self) -> Option<i64> {
        median_sorted(&self.sorted_intervals)
    }

    fn push_interval(&mut self, dt: i64) {
        if self.intervals.len() == INTERVAL_WINDOW
            && let Some(removed) = self.intervals.pop_front()
            && let Ok(index) = self.sorted_intervals.binary_search(&removed)
        {
            self.sorted_intervals.remove(index);
        }
        self.intervals.push_back(dt);
        let index = self
            .sorted_intervals
            .binary_search(&dt)
            .unwrap_or_else(|index| index);
        self.sorted_intervals.insert(index, dt);
    }

    /// 板更新の取引所時刻を観測する。
    /// 差分更新を一度でも観測した後は全体板の更新を無視する。
    pub fn observe(&mut self, exchange_ms: i64, is_diff: bool) {
        if is_diff {
            if !self.saw_diff {
                self.saw_diff = true;
                self.prev_ts = Some(exchange_ms);
                self.intervals.clear();
                self.sorted_intervals.clear();
                self.samples.clear();
                self.estimated_window = None;
                return;
            }
        } else if self.saw_diff {
            return;
        }
        let Some(prev) = self.prev_ts else {
            self.prev_ts = Some(exchange_ms);
            return;
        };
        if exchange_ms <= prev {
            return;
        }
        self.prev_ts = Some(exchange_ms);
        let dt = exchange_ms - prev;
        let baseline = self.baseline_delta();
        let threshold = match baseline {
            Some(delta) => self
                .config
                .min_gap_ms
                .max((delta as f64 * self.config.gap_multiplier).round() as i64),
            None => self.config.min_gap_ms,
        };
        let is_gap = dt >= threshold && dt <= self.config.max_gap_ms;
        if dt < self.config.max_gap_ms {
            self.push_interval(dt);
        }
        if !is_gap {
            return;
        }
        if self.samples.len() == self.config.history_minutes {
            self.samples.pop_front();
        }
        self.samples.push_back((
            prev.rem_euclid(MINUTE_MS),
            exchange_ms.rem_euclid(MINUTE_MS),
        ));
        self.recompute();
    }

    /// 現在利用するストール窓。推定前は初期窓を返す。
    pub fn current_window(&self) -> Option<MinuteStallWindow> {
        self.estimated_window.or(self.config.initial_window)
    }

    /// 観測から推定した窓。初期窓は含まない。
    pub fn estimated_window(&self) -> Option<MinuteStallWindow> {
        self.estimated_window
    }

    fn recompute(&mut self) {
        let Some(delta_ws_ms) = self.baseline_delta() else {
            return;
        };
        if delta_ws_ms <= 0 || self.samples.is_empty() {
            return;
        }
        let mut bins = [0usize; BIN_COUNT];
        for &(_, first_after) in &self.samples {
            let bin = ((first_after.rem_euclid(MINUTE_MS) / BIN_MS) as usize).min(BIN_COUNT - 1);
            bins[bin] += 1;
        }
        let mut best_start = 0usize;
        let mut best_count = 0usize;
        for start in 0..BIN_COUNT {
            let count: usize = (0..MODAL_BIN_WIDTH)
                .map(|offset| bins[(start + offset) % BIN_COUNT])
                .sum();
            if count > best_count {
                best_count = count;
                best_start = start;
            }
        }
        let window_start = best_start as i64 * BIN_MS;
        let cluster: Vec<(i64, i64)> = self
            .samples
            .iter()
            .copied()
            .filter(|&(_, first_after)| {
                (first_after.rem_euclid(MINUTE_MS) - window_start).rem_euclid(MINUTE_MS)
                    < MODAL_WINDOW_MS
            })
            .collect();
        if cluster.len() < self.config.min_gap_samples {
            return;
        }
        let first_values: Vec<i64> = cluster.iter().map(|&(_, after)| after).collect();
        let last_values: Vec<i64> = cluster.iter().map(|&(before, _)| before).collect();
        let Some(median_first) = circular_median(&first_values) else {
            return;
        };
        let Some(median_last) = circular_median(&last_values) else {
            return;
        };
        let end_ms_of_min = (median_first - delta_ws_ms / 2).rem_euclid(MINUTE_MS);
        let start_ms_of_min =
            (median_last - (0.7 * delta_ws_ms as f64).round() as i64).rem_euclid(MINUTE_MS);
        if start_ms_of_min == end_ms_of_min {
            return;
        }
        self.estimated_window = Some(MinuteStallWindow {
            start_ms_of_min,
            end_ms_of_min,
            probability: self.config.probability,
            release_jitter_std_ms: self.config.release_jitter_std_ms,
            max_jitter_ms: self.config.max_jitter_ms,
        });
    }
}

fn median_sorted(values: &[i64]) -> Option<i64> {
    let len = values.len();
    if len == 0 {
        return None;
    }
    if len % 2 == 1 {
        Some(values[len / 2])
    } else {
        Some((values[len / 2 - 1] + values[len / 2]) / 2)
    }
}

fn circular_median(values: &[i64]) -> Option<i64> {
    let anchor = values.first().copied()?;
    let mut unwrapped: Vec<i64> = values
        .iter()
        .map(|&value| anchor + shortest_delta(value, anchor))
        .collect();
    unwrapped.sort_unstable();
    let len = unwrapped.len();
    let median = if len % 2 == 1 {
        unwrapped[len / 2]
    } else {
        (unwrapped[len / 2 - 1] + unwrapped[len / 2]).div_euclid(2)
    };
    Some(median.rem_euclid(MINUTE_MS))
}

fn shortest_delta(value: i64, anchor: i64) -> i64 {
    (value - anchor + MINUTE_MS / 2).rem_euclid(MINUTE_MS) - MINUTE_MS / 2
}

/// 取引所時計の入力時刻へ分内ストールを適用する。
/// 同じ分に属する要求は同じ乱数から同じ解除時刻を受け取る。
pub fn apply_minute_stall(
    entry_exchange_ms: i64,
    window: impl std::borrow::Borrow<MinuteStallWindow>,
    seed: u64,
) -> (i64, bool) {
    let window = *window.borrow();
    let rem = entry_exchange_ms.rem_euclid(MINUTE_MS);
    let in_window = if window.start_ms_of_min <= window.end_ms_of_min {
        rem >= window.start_ms_of_min && rem <= window.end_ms_of_min
    } else {
        rem >= window.start_ms_of_min || rem <= window.end_ms_of_min
    };
    if !in_window {
        return (entry_exchange_ms, false);
    }
    let minute = entry_exchange_ms.div_euclid(MINUTE_MS);
    let instance_minute =
        if window.start_ms_of_min > window.end_ms_of_min && rem <= window.end_ms_of_min {
            minute - 1
        } else {
            minute
        };
    let mut rng = DeterministicRng::for_stream(seed, STALL_STREAM_TAG, instance_minute as u64);
    if rng.next_f64() >= window.probability {
        return (entry_exchange_ms, false);
    }
    let jitter = (rng.next_standard_normal() * window.release_jitter_std_ms)
        .round()
        .clamp(-(window.max_jitter_ms as f64), window.max_jitter_ms as f64) as i64;
    let window_end = instance_minute
        .saturating_mul(MINUTE_MS)
        .saturating_add(if window.start_ms_of_min > window.end_ms_of_min {
            MINUTE_MS
        } else {
            0
        })
        .saturating_add(window.end_ms_of_min);
    let release = window_end.saturating_add(jitter);
    let adjusted = entry_exchange_ms.max(release);
    (adjusted, adjusted > entry_exchange_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start: i64, end: i64) -> MinuteStallWindow {
        MinuteStallWindow {
            start_ms_of_min: start,
            end_ms_of_min: end,
            probability: 1.0,
            release_jitter_std_ms: 0.0,
            max_jitter_ms: 0,
        }
    }

    fn feed_stall_minutes(
        estimator: &mut DepthStallEstimator,
        start_time_ms: i64,
        minutes: i64,
        stall_start: i64,
        stall_end: i64,
    ) {
        let end_time = start_time_ms + minutes * MINUTE_MS;
        let mut t = start_time_ms;
        while t < end_time {
            let ms = t.rem_euclid(MINUTE_MS);
            if !(stall_start..=stall_end).contains(&ms) {
                estimator.observe(t, true);
            }
            t += 352;
        }
    }

    #[test]
    fn warmup_uses_initial_window_and_depth_whole_is_ignored_after_diff() {
        let initial = window(10_000, 11_000);
        let mut config = AdaptiveMinuteStallConfig {
            initial_window: Some(initial),
            ..Default::default()
        };
        config.min_gap_samples = 2;
        config.history_minutes = 8;
        let mut estimator = DepthStallEstimator::new(config);
        assert_eq!(estimator.current_window(), Some(initial));
        assert_eq!(estimator.estimated_window(), None);
        for t in [0, 352, 704, 1_056] {
            estimator.observe(t, true);
        }
        assert_eq!(estimator.estimated_window(), None);
        // 差分を観測した後は全体板を無視する。無視されなければ大きな間隔が
        // ストールとして記録され、推定窓が作られてしまう。
        let mut whole_time = 1_056;
        for _ in 0..10 {
            whole_time += 1_500;
            estimator.observe(whole_time, false);
        }
        assert_eq!(estimator.estimated_window(), None);
        assert_eq!(estimator.current_window(), Some(initial));
        // 差分の間隔は直前の差分から続く。
        estimator.observe(1_056 + 352, true);
    }

    #[test]
    fn estimates_stall_window_from_synthetic_diff_stream_and_adapts_to_phase_shift() {
        let mut estimator = DepthStallEstimator::new(AdaptiveMinuteStallConfig::default());
        feed_stall_minutes(&mut estimator, 0, 120, 42_450, 43_236);
        let first = estimator.estimated_window().expect("estimated window");
        assert!(
            (first.start_ms_of_min - 42_450).abs() <= 550,
            "start={}",
            first.start_ms_of_min
        );
        assert!(
            (first.end_ms_of_min - 43_236).abs() <= 150,
            "end={}",
            first.end_ms_of_min
        );
        assert_eq!(first.probability, 0.928);
        assert_eq!(first.release_jitter_std_ms, 70.0);
        assert_eq!(first.max_jitter_ms, 250);

        feed_stall_minutes(&mut estimator, 120 * MINUTE_MS, 180, 15_000, 15_800);
        let shifted = estimator.estimated_window().expect("shifted window");
        assert!(
            (shifted.start_ms_of_min - 15_000).abs() <= 550,
            "start={}",
            shifted.start_ms_of_min
        );
        assert!(
            (shifted.end_ms_of_min - 15_800).abs() <= 150,
            "end={}",
            shifted.end_ms_of_min
        );
    }

    #[test]
    fn first_depth_diff_resets_depth_whole_warmup_state() {
        let mut config = AdaptiveMinuteStallConfig {
            history_minutes: 8,
            min_gap_samples: 1,
            ..Default::default()
        };
        config.initial_window = None;
        let mut estimator = DepthStallEstimator::new(config);
        // 全体板だけで作った大きな間隔とギャップ標本が残っていないことを確認する。
        for minute in 0..6 {
            estimator.observe(minute * 2_000, false);
        }
        assert!(!estimator.intervals.is_empty());
        assert!(!estimator.samples.is_empty());
        assert!(estimator.estimated_window().is_some());

        // 最初の差分更新で全体板由来のウォームアップ状態を破棄する。
        estimator.observe(20_000, true);
        assert_eq!(estimator.prev_ts, Some(20_000));
        assert!(estimator.intervals.is_empty());
        assert!(estimator.sorted_intervals.is_empty());
        assert!(estimator.samples.is_empty());
        assert_eq!(estimator.estimated_window(), None);

        estimator.observe(20_352, true);
        assert_eq!(
            estimator.intervals.iter().copied().collect::<Vec<_>>(),
            [352]
        );
        estimator.observe(20_704, true);
        assert_eq!(
            estimator.intervals.iter().copied().collect::<Vec<_>>(),
            [352, 352]
        );
    }

    #[test]
    fn stalled_flag_is_false_when_negative_jitter_adds_no_delay() {
        let window = MinuteStallWindow {
            start_ms_of_min: 1_000,
            end_ms_of_min: 1_100,
            probability: 1.0,
            release_jitter_std_ms: 70.0,
            max_jitter_ms: 250,
        };
        let entry = 1_100;
        let mut saw_delayed = false;
        let mut saw_not_delayed = false;
        for seed in 0..100 {
            let mut rng = DeterministicRng::for_stream(seed, STALL_STREAM_TAG, 0);
            assert!(rng.next_f64() < window.probability);
            let jitter = (rng.next_standard_normal() * window.release_jitter_std_ms)
                .round()
                .clamp(-(window.max_jitter_ms as f64), window.max_jitter_ms as f64)
                as i64;
            let expected = entry.max(window.end_ms_of_min + jitter);
            let (adjusted, stalled) = apply_minute_stall(entry, window, seed);
            assert_eq!(adjusted, expected);
            assert_eq!(stalled, expected > entry);
            if adjusted > entry {
                saw_delayed = true;
            } else {
                saw_not_delayed = true;
            }
        }
        assert!(saw_delayed);
        assert!(saw_not_delayed);
    }

    #[test]
    fn stall_window_wraps_across_minute_boundary_and_shares_minute_instance() {
        let window = window(59_000, 2_000);
        let before_wrap = 2 * MINUTE_MS + 59_500;
        let after_wrap = 3 * MINUTE_MS + 1_000;
        let outside = 3 * MINUTE_MS + 3_000;
        let (first, first_stalled) = apply_minute_stall(before_wrap, window, 1);
        let (second, second_stalled) = apply_minute_stall(after_wrap, window, 1);
        assert_eq!(first_stalled, true);
        assert_eq!(second_stalled, true);
        assert_eq!(first, 3 * MINUTE_MS + 2_000);
        assert_eq!(second, 3 * MINUTE_MS + 2_000);
        let (unchanged, stalled) = apply_minute_stall(outside, window, 1);
        assert_eq!((unchanged, stalled), (outside, false));
    }
}
