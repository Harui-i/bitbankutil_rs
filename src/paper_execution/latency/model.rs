//! paper tradingの注文・照会・通知・ストール・ワーカーの遅延モデル。
use crate::paper_execution::PaperExecutionError;
use serde::{Deserialize, Serialize};

/// SplitMix64とBox-Mullerによる決定論的な乱数生成器。
/// 同じseed・ストリーム・カウンタからは常に同じ列を返す。
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
    spare_normal: Option<f64>,
}

impl DeterministicRng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed,
            spare_normal: None,
        }
    }

    /// 独立した乱数ストリームを派生する。
    /// ストリームタグとカウンタを混ぜ、別操作の乱数消費が他へ影響しないようにする。
    pub fn for_stream(seed: u64, stream_tag: u64, counter: u64) -> Self {
        let mut state = seed;
        state ^= stream_tag.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        state = splitmix64(state);
        state ^= counter.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        state = splitmix64(state);
        Self {
            state,
            spare_normal: None,
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        splitmix64(self.state)
    }

    /// `[0, 1)` の一様乱数。
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / (1u64 << 53) as f64)
    }

    /// `[0, n)` の一様整数。`n == 0` の場合は0。
    pub fn next_usize(&mut self, n: usize) -> usize {
        if n <= 1 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    /// 標準正規分布に従う乱数（Box-Muller法）。
    pub fn next_standard_normal(&mut self) -> f64 {
        if let Some(spare) = self.spare_normal.take() {
            return spare;
        }
        let u1 = (((self.next_u64() >> 11) as f64) + 0.5) * (1.0 / (1u64 << 53) as f64);
        let u2 = ((self.next_u64() >> 11) as f64) * (1.0 / (1u64 << 53) as f64);
        let radius = (-2.0 * u1.ln()).sqrt();
        let theta = std::f64::consts::TAU * u2;
        self.spare_normal = Some(radius * theta.sin());
        radius * theta.cos()
    }
}

fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightedLatencyDistribution {
    pub weight: f64,
    pub distribution: LatencyDistribution,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LatencyDistribution {
    Fixed {
        ms: i64,
    },
    Normal {
        mean_ms: f64,
        std_ms: f64,
        min_ms: i64,
        max_ms: Option<i64>,
    },
    ShiftedLogNormal {
        shift_ms: f64,
        mu: f64,
        sigma: f64,
        max_ms: Option<i64>,
    },
    Mixture {
        components: Vec<WeightedLatencyDistribution>,
    },
}

impl Default for LatencyDistribution {
    fn default() -> Self {
        Self::Fixed { ms: 0 }
    }
}

impl From<i64> for LatencyDistribution {
    fn from(ms: i64) -> Self {
        Self::fixed(ms)
    }
}

const MAX_MIXTURE_DEPTH: usize = 8;
const MAX_SAMPLE_MS: i64 = i64::MAX / 2;

impl LatencyDistribution {
    pub fn fixed(ms: i64) -> Self {
        Self::Fixed { ms }
    }

    pub fn normal(mean_ms: f64, std_ms: f64, min_ms: i64, max_ms: Option<i64>) -> Self {
        Self::Normal {
            mean_ms,
            std_ms,
            min_ms,
            max_ms,
        }
    }

    pub fn shifted_log_normal(shift_ms: f64, mu: f64, sigma: f64, max_ms: Option<i64>) -> Self {
        Self::ShiftedLogNormal {
            shift_ms,
            mu,
            sigma,
            max_ms,
        }
    }

    pub fn mixture(components: Vec<WeightedLatencyDistribution>) -> Self {
        Self::Mixture { components }
    }

    /// 分布のパラメータを検証する。不正な値は `PaperExecutionError::InvalidClock` を返す。
    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        self.validate_depth(1)
    }

    fn validate_depth(&self, depth: usize) -> Result<(), PaperExecutionError> {
        match self {
            Self::Fixed { ms } => {
                if *ms < 0 {
                    return Err(PaperExecutionError::InvalidClock);
                }
            }
            Self::Normal {
                mean_ms,
                std_ms,
                min_ms,
                max_ms,
            } => {
                if !mean_ms.is_finite()
                    || !std_ms.is_finite()
                    || *std_ms < 0.0
                    || *min_ms < 0
                    || max_ms.is_some_and(|m| m < *min_ms)
                {
                    return Err(PaperExecutionError::InvalidClock);
                }
            }
            Self::ShiftedLogNormal {
                shift_ms,
                mu,
                sigma,
                max_ms,
            } => {
                if !shift_ms.is_finite()
                    || *shift_ms < 0.0
                    || !mu.is_finite()
                    || !sigma.is_finite()
                    || *sigma < 0.0
                    || max_ms.is_some_and(|m| m < 0 || (m as f64) < *shift_ms)
                {
                    return Err(PaperExecutionError::InvalidClock);
                }
            }
            Self::Mixture { components } => {
                if depth > MAX_MIXTURE_DEPTH || components.is_empty() {
                    return Err(PaperExecutionError::InvalidClock);
                }
                let mut total = 0.0;
                for component in components {
                    if !component.weight.is_finite() || component.weight <= 0.0 {
                        return Err(PaperExecutionError::InvalidClock);
                    }
                    total += component.weight;
                    if !total.is_finite() {
                        return Err(PaperExecutionError::InvalidClock);
                    }
                    component.distribution.validate_depth(depth + 1)?;
                }
                if !total.is_finite() || total <= 0.0 {
                    return Err(PaperExecutionError::InvalidClock);
                }
            }
        }
        Ok(())
    }

    /// 決定的な乱数器から整数ミリ秒の遅延を標本化する。
    pub fn sample(&self, rng: &mut DeterministicRng) -> i64 {
        match self {
            Self::Fixed { ms } => (*ms).max(0),
            Self::Normal {
                mean_ms,
                std_ms,
                min_ms,
                max_ms,
            } => {
                let z = rng.next_standard_normal();
                let upper = max_ms.unwrap_or(MAX_SAMPLE_MS);
                clamp_rounded(mean_ms + std_ms * z, *min_ms, upper)
            }
            Self::ShiftedLogNormal {
                shift_ms,
                mu,
                sigma,
                max_ms,
            } => {
                let z = rng.next_standard_normal();
                let upper = max_ms.unwrap_or(MAX_SAMPLE_MS);
                let exponent = mu + sigma * z;
                if exponent > 700.0 {
                    return upper;
                }
                let value = shift_ms + exponent.exp();
                clamp_rounded(value, 0, upper)
            }
            Self::Mixture { components } => {
                let total: f64 = components.iter().map(|c| c.weight).sum();
                let mut pick = rng.next_f64() * total;
                for (index, component) in components.iter().enumerate() {
                    if pick < component.weight || index + 1 == components.len() {
                        return component.distribution.sample(rng);
                    }
                    pick -= component.weight;
                }
                0
            }
        }
    }
}

fn clamp_rounded(value: f64, lower: i64, upper: i64) -> i64 {
    let lower = lower.max(0);
    let upper = upper.max(lower);
    if value.is_nan() || value <= lower as f64 {
        return lower;
    }
    if value >= upper as f64 {
        return upper;
    }
    (value.round() as i64).clamp(lower, upper)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperOperationLatency {
    pub entry: LatencyDistribution,
    pub response: LatencyDistribution,
}

impl Default for PaperOperationLatency {
    fn default() -> Self {
        Self::fixed(0, 0)
    }
}

impl PaperOperationLatency {
    pub fn fixed(entry_ms: i64, response_ms: i64) -> Self {
        Self {
            entry: LatencyDistribution::fixed(entry_ms),
            response: LatencyDistribution::fixed(response_ms),
        }
    }

    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        self.entry.validate()?;
        self.response.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperCancellationLatency {
    pub entry: LatencyDistribution,
    pub response: LatencyDistribution,
    /// 取消対象が空のときに早期返却するための遅延。
    pub fast_empty: Option<PaperOperationLatency>,
}

impl Default for PaperCancellationLatency {
    fn default() -> Self {
        Self {
            entry: LatencyDistribution::default(),
            response: LatencyDistribution::default(),
            fast_empty: None,
        }
    }
}

impl PaperCancellationLatency {
    pub fn fixed(entry_ms: i64, response_ms: i64) -> Self {
        Self {
            entry: LatencyDistribution::fixed(entry_ms),
            response: LatencyDistribution::fixed(response_ms),
            fast_empty: None,
        }
    }

    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        self.entry.validate()?;
        self.response.validate()?;
        if let Some(fast_empty) = &self.fast_empty {
            fast_empty.validate()?;
        }
        Ok(())
    }
}

impl From<PaperOperationLatency> for PaperCancellationLatency {
    fn from(operation: PaperOperationLatency) -> Self {
        Self {
            entry: operation.entry,
            response: operation.response,
            fast_empty: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MinuteStallWindow {
    pub start_ms_of_min: i64,
    pub end_ms_of_min: i64,
    pub probability: f64,
    pub release_jitter_std_ms: f64,
    pub max_jitter_ms: i64,
}

impl MinuteStallWindow {
    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        if !(0..60_000).contains(&self.start_ms_of_min)
            || !(0..60_000).contains(&self.end_ms_of_min)
            || self.start_ms_of_min == self.end_ms_of_min
            || !self.probability.is_finite()
            || !(0.0..=1.0).contains(&self.probability)
            || !self.release_jitter_std_ms.is_finite()
            || self.release_jitter_std_ms < 0.0
            || self.max_jitter_ms < 0
        {
            return Err(PaperExecutionError::InvalidClock);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveMinuteStallConfig {
    pub initial_window: Option<MinuteStallWindow>,
    pub probability: f64,
    pub release_jitter_std_ms: f64,
    pub max_jitter_ms: i64,
    pub history_minutes: usize,
    pub min_gap_samples: usize,
    pub min_gap_ms: i64,
    pub gap_multiplier: f64,
    pub max_gap_ms: i64,
}

impl Default for AdaptiveMinuteStallConfig {
    fn default() -> Self {
        Self {
            initial_window: None,
            probability: 0.928,
            release_jitter_std_ms: 70.0,
            max_jitter_ms: 250,
            history_minutes: 120,
            min_gap_samples: 10,
            min_gap_ms: 500,
            gap_multiplier: 1.7,
            max_gap_ms: 3_000,
        }
    }
}

impl AdaptiveMinuteStallConfig {
    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        if let Some(window) = self.initial_window {
            window.validate()?;
        }
        if !self.probability.is_finite()
            || !(0.0..=1.0).contains(&self.probability)
            || !self.release_jitter_std_ms.is_finite()
            || self.release_jitter_std_ms < 0.0
            || self.max_jitter_ms < 0
            || self.history_minutes == 0
            || self.min_gap_samples == 0
            || self.min_gap_samples > self.history_minutes
            || self.min_gap_ms <= 0
            || !self.gap_multiplier.is_finite()
            || self.gap_multiplier <= 1.0
            || self.max_gap_ms < self.min_gap_ms
        {
            return Err(PaperExecutionError::InvalidClock);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MinuteStallModel {
    #[default]
    None,
    Fixed(MinuteStallWindow),
    Adaptive(AdaptiveMinuteStallConfig),
}

impl MinuteStallModel {
    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        match self {
            Self::None => Ok(()),
            Self::Fixed(window) => window.validate(),
            Self::Adaptive(config) => config.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerPoolConfig {
    pub worker_count: usize,
    pub handover: LatencyDistribution,
}

impl WorkerPoolConfig {
    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        if self.worker_count == 0 {
            return Err(PaperExecutionError::InvalidClock);
        }
        self.handover.validate()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaperLatencyConfig {
    pub seed: u64,
    pub placement: PaperOperationLatency,
    pub cancellation: PaperCancellationLatency,
    pub orders_query: PaperOperationLatency,
    pub balances_query: PaperOperationLatency,
    /// 内部取引所の状態変化からローカル通知までの遅延。
    pub notification: LatencyDistribution,
    pub minute_stall: MinuteStallModel,
    /// 発注・取消だけを共有するPOSTワーカーの同時実行数モデル。
    pub post_worker_pool: Option<WorkerPoolConfig>,
}

impl PaperLatencyConfig {
    /// 検証済みのBitbank現物API遅延プリセット。
    /// ストール・衝突・空取消を除いた通常応答の分布を組み合わせる。
    pub fn bitbank_spot_realistic(seed: u64) -> Self {
        Self {
            seed,
            placement: PaperOperationLatency {
                entry: LatencyDistribution::shifted_log_normal(28.5, 2.63, 0.695, Some(1_000)),
                response: LatencyDistribution::mixture(vec![
                    WeightedLatencyDistribution {
                        weight: 0.272,
                        distribution: LatencyDistribution::normal(19.3, 2.8, 10, Some(30)),
                    },
                    WeightedLatencyDistribution {
                        weight: 0.728,
                        distribution: LatencyDistribution::shifted_log_normal(
                            21.5,
                            2.70,
                            0.678,
                            Some(1_000),
                        ),
                    },
                ]),
            },
            cancellation: PaperCancellationLatency {
                entry: LatencyDistribution::shifted_log_normal(17.0, 3.05, 0.695, Some(1_000)),
                response: LatencyDistribution::shifted_log_normal(97.0, 2.753, 0.510, Some(1_000)),
                fast_empty: Some(PaperOperationLatency {
                    entry: LatencyDistribution::shifted_log_normal(8.0, 1.82, 0.65, Some(500)),
                    response: LatencyDistribution::shifted_log_normal(8.0, 1.82, 0.65, Some(500)),
                }),
            },
            orders_query: PaperOperationLatency::fixed(20, 20),
            balances_query: PaperOperationLatency::fixed(20, 20),
            notification: LatencyDistribution::fixed(20),
            minute_stall: MinuteStallModel::Adaptive(AdaptiveMinuteStallConfig {
                initial_window: Some(MinuteStallWindow {
                    start_ms_of_min: 42_450,
                    end_ms_of_min: 43_236,
                    probability: 0.928,
                    release_jitter_std_ms: 70.0,
                    max_jitter_ms: 250,
                }),
                ..Default::default()
            }),
            post_worker_pool: Some(WorkerPoolConfig {
                worker_count: 18,
                handover: LatencyDistribution::normal(29.4, 8.0, 5, Some(100)),
            }),
        }
    }

    pub fn validate(&self) -> Result<(), PaperExecutionError> {
        self.placement.validate()?;
        self.cancellation.validate()?;
        self.orders_query.validate()?;
        self.balances_query.validate()?;
        self.notification.validate()?;
        self.minute_stall.validate()?;
        if let Some(pool) = &self.post_worker_pool {
            pool.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_many(dist: &LatencyDistribution, seed: u64, count: usize) -> Vec<i64> {
        let mut rng = DeterministicRng::new(seed);
        (0..count).map(|_| dist.sample(&mut rng)).collect()
    }

    fn quantile(sorted: &[i64], q: f64) -> i64 {
        let index = ((sorted.len() - 1) as f64 * q).round() as usize;
        sorted[index]
    }

    fn nested_mixture(depth: usize) -> LatencyDistribution {
        let mut dist = LatencyDistribution::fixed(10);
        for _ in 0..depth {
            dist = LatencyDistribution::mixture(vec![WeightedLatencyDistribution {
                weight: 1.0,
                distribution: dist,
            }]);
        }
        dist
    }

    #[test]
    fn validation_accepts_boundaries_and_rejects_invalid_values() {
        assert!(LatencyDistribution::fixed(0).validate().is_ok());
        assert!(LatencyDistribution::fixed(-1).validate().is_err());
        assert!(
            LatencyDistribution::normal(10.0, 1.0, 0, Some(100))
                .validate()
                .is_ok()
        );
        assert!(
            LatencyDistribution::normal(f64::NAN, 1.0, 0, None)
                .validate()
                .is_err()
        );
        assert!(
            LatencyDistribution::normal(10.0, -0.1, 0, None)
                .validate()
                .is_err()
        );
        assert!(
            LatencyDistribution::normal(10.0, 1.0, 10, Some(9))
                .validate()
                .is_err()
        );
        assert!(
            LatencyDistribution::shifted_log_normal(10.0, 1.0, 0.5, Some(10))
                .validate()
                .is_ok()
        );
        assert!(
            LatencyDistribution::shifted_log_normal(10.0, 1.0, 0.5, Some(9))
                .validate()
                .is_err()
        );
        assert!(
            LatencyDistribution::shifted_log_normal(-1.0, 1.0, 0.5, None)
                .validate()
                .is_err()
        );
        assert!(LatencyDistribution::mixture(vec![]).validate().is_err());
        assert!(
            LatencyDistribution::mixture(vec![WeightedLatencyDistribution {
                weight: 0.0,
                distribution: LatencyDistribution::fixed(1),
            }])
            .validate()
            .is_err()
        );
        assert!(
            LatencyDistribution::mixture(vec![
                WeightedLatencyDistribution {
                    weight: f64::MAX,
                    distribution: LatencyDistribution::fixed(1),
                },
                WeightedLatencyDistribution {
                    weight: f64::MAX,
                    distribution: LatencyDistribution::fixed(1),
                },
            ])
            .validate()
            .is_err()
        );
        assert!(nested_mixture(8).validate().is_ok());
        assert!(nested_mixture(9).validate().is_err());

        let preset = PaperLatencyConfig::bitbank_spot_realistic(7);
        assert!(preset.validate().is_ok());
        assert!(PaperLatencyConfig::default().validate().is_ok());

        let bad_window = MinuteStallWindow {
            start_ms_of_min: 60_000,
            end_ms_of_min: 1_000,
            probability: 0.5,
            release_jitter_std_ms: 10.0,
            max_jitter_ms: 20,
        };
        assert!(bad_window.validate().is_err());
        let same_window = MinuteStallWindow {
            start_ms_of_min: 1_000,
            end_ms_of_min: 1_000,
            ..bad_window
        };
        assert!(same_window.validate().is_err());
        let wrap_window = MinuteStallWindow {
            start_ms_of_min: 59_000,
            end_ms_of_min: 1_000,
            ..bad_window
        };
        assert!(wrap_window.validate().is_ok());

        let mut adaptive = AdaptiveMinuteStallConfig::default();
        assert!(adaptive.validate().is_ok());
        adaptive.history_minutes = 0;
        assert!(adaptive.validate().is_err());
        let mut adaptive = AdaptiveMinuteStallConfig::default();
        adaptive.min_gap_samples = adaptive.history_minutes + 1;
        assert!(adaptive.validate().is_err());
        let mut adaptive = AdaptiveMinuteStallConfig::default();
        adaptive.gap_multiplier = 1.0;
        assert!(adaptive.validate().is_err());
        let mut adaptive = AdaptiveMinuteStallConfig::default();
        adaptive.max_gap_ms = adaptive.min_gap_ms - 1;
        assert!(adaptive.validate().is_err());

        assert!(
            WorkerPoolConfig {
                worker_count: 0,
                handover: LatencyDistribution::fixed(0),
            }
            .validate()
            .is_err()
        );
        assert!(
            WorkerPoolConfig {
                worker_count: 1,
                handover: LatencyDistribution::fixed(-1),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn sampling_is_deterministic_and_seed_sensitive() {
        let distributions = [
            LatencyDistribution::normal(30.0, 5.0, 0, Some(100)),
            LatencyDistribution::shifted_log_normal(10.0, 2.0, 0.5, Some(500)),
            LatencyDistribution::mixture(vec![
                WeightedLatencyDistribution {
                    weight: 0.3,
                    distribution: LatencyDistribution::fixed(10),
                },
                WeightedLatencyDistribution {
                    weight: 0.7,
                    distribution: LatencyDistribution::fixed(100),
                },
            ]),
        ];
        for distribution in distributions {
            let a = sample_many(&distribution, 42, 200);
            let b = sample_many(&distribution, 42, 200);
            let c = sample_many(&distribution, 43, 200);
            assert_eq!(a, b);
            assert_ne!(a, c);
        }
        let mut counts = [0usize; 2];
        let mixture = LatencyDistribution::mixture(vec![
            WeightedLatencyDistribution {
                weight: 0.3,
                distribution: LatencyDistribution::fixed(10),
            },
            WeightedLatencyDistribution {
                weight: 0.7,
                distribution: LatencyDistribution::fixed(100),
            },
        ]);
        for value in sample_many(&mixture, 9, 20_000) {
            if value == 10 {
                counts[0] += 1;
            } else if value == 100 {
                counts[1] += 1;
            } else {
                panic!("unexpected mixture sample {value}");
            }
        }
        let low_fraction = counts[0] as f64 / 20_000.0;
        assert!((0.28..0.32).contains(&low_fraction), "{low_fraction}");
    }

    #[test]
    fn realistic_preset_quantiles_are_plausible() {
        let config = PaperLatencyConfig::bitbank_spot_realistic(12345);
        let check = |dist: &LatencyDistribution,
                     seed: u64,
                     min_allowed: i64,
                     max_allowed: i64,
                     mean_range: (f64, f64),
                     median_range: (f64, f64)| {
            let mut values = sample_many(dist, seed, 20_000);
            assert!(
                values
                    .iter()
                    .all(|v| *v >= min_allowed && *v <= max_allowed)
            );
            values.sort_unstable();
            let mean = values.iter().sum::<i64>() as f64 / values.len() as f64;
            let median = quantile(&values, 0.5) as f64;
            assert!(
                mean_range.0 <= mean && mean <= mean_range.1,
                "mean {mean} outside {mean_range:?}"
            );
            assert!(
                median_range.0 <= median && median <= median_range.1,
                "median {median} outside {median_range:?}"
            );
        };
        check(
            &config.placement.entry,
            1,
            29,
            1_000,
            (42.0, 52.0),
            (38.0, 47.0),
        );
        check(
            &config.placement.response,
            2,
            10,
            1_000,
            (30.0, 40.0),
            (28.0, 38.0),
        );
        check(
            &config.cancellation.entry,
            3,
            17,
            1_000,
            (39.0, 50.0),
            (35.0, 44.0),
        );
        check(
            &config.cancellation.response,
            4,
            97,
            1_000,
            (108.0, 122.0),
            (110.0, 120.0),
        );
        let fast = config.cancellation.fast_empty.as_ref().unwrap();
        check(&fast.entry, 5, 8, 500, (13.0, 19.0), (12.0, 18.0));
        check(&fast.response, 6, 8, 500, (13.0, 19.0), (12.0, 18.0));

        let json = serde_json::to_value(&config).unwrap();
        let restored: PaperLatencyConfig = serde_json::from_value(json).unwrap();
        assert_eq!(restored, config);
    }
}
