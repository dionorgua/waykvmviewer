//! Bounded, clock-independent chunk consistency policy.

use crate::capture_quality::CaptureTimingOptions;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityOptions {
    pub chunks: usize,
    pub bad_chunks: usize,
    pub scenario_retries: usize,
    pub threshold: Duration,
    pub delivery_threshold_pct: u8,
    pub extra_chunks: usize,
    pub uncertainty: Duration,
    pub capture_timing: CaptureTimingOptions,
}

impl Default for QualityOptions {
    fn default() -> Self {
        Self {
            chunks: 7,
            bad_chunks: 2,
            scenario_retries: 3,
            threshold: Duration::from_millis(8),
            delivery_threshold_pct: 10,
            extra_chunks: 14,
            uncertainty: Duration::from_millis(3),
            capture_timing: CaptureTimingOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkStatus {
    Pending,
    Accepted,
    Different,
    TargetDisturbed,
    StaleVideo,
    CaptureRateDrop,
    CaptureTimingDrop,
    InjectionTiming,
    NoSamples,
    Interrupted,
}

impl ChunkStatus {
    pub fn is_candidate(self) -> bool {
        matches!(self, Self::Pending | Self::Accepted | Self::Different)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "unresolved",
            Self::Accepted => "accepted",
            Self::Different => "inconsistent",
            Self::TargetDisturbed => "target_disturbed",
            Self::StaleVideo => "stale_video",
            Self::CaptureRateDrop => "capture_rate_drop",
            Self::CaptureTimingDrop => "capture_timing_drop",
            Self::InjectionTiming => "injection_timing",
            Self::NoSamples => "no_samples",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug)]
pub struct ChunkScore {
    pub latencies_ms: Vec<f64>,
    pub delivery_pct: Option<f64>,
    pub status: ChunkStatus,
}

/// Find a unique largest group whose members all agree within the threshold.
/// A tie stays unresolved; no preference is given to lower latency or earlier data.
pub fn classify(scores: &mut [ChunkScore], options: QualityOptions) {
    let candidates: Vec<_> = scores
        .iter()
        .enumerate()
        .filter_map(|(i, score)| score.status.is_candidate().then_some(i))
        .collect();
    // A score has one dimension (keys) or two (jump+click or movement latency+delivery).
    // Delivery has its own percentage-point tolerance, separate from milliseconds.
    let values: Vec<_> = scores
        .iter()
        .map(|score| {
            let mut values = score.latencies_ms.clone();
            values.extend(score.delivery_pct);
            values
        })
        .collect();
    // Enumerating lower bounds finds every maximal group within an L-infinity
    // threshold box, without chaining gradual drift or preferring early data.
    let dimensions = candidates.first().map_or(0, |&i| values[i].len());
    let latency_dimensions = candidates
        .first()
        .map_or(0, |&i| scores[i].latencies_ms.len());
    let threshold_ms = options.threshold.as_secs_f64() * 1000.0;
    let mut groups = Vec::new();
    if (1..=2).contains(&dimensions) {
        for &x in &candidates {
            if values[x].len() != dimensions {
                continue;
            }
            for &y in &candidates {
                if values[y].len() != dimensions {
                    continue;
                }
                let group: Vec<_> = candidates
                    .iter()
                    .copied()
                    .filter(|&i| {
                        let candidate = &values[i];
                        candidate.len() == dimensions
                            && scores[i].latencies_ms.len() == latency_dimensions
                            && candidate.iter().enumerate().all(|(dimension, value)| {
                                let lower = values[if dimension == 0 { x } else { y }][dimension];
                                let tolerance = if dimension < latency_dimensions {
                                    threshold_ms
                                } else {
                                    f64::from(options.delivery_threshold_pct)
                                };
                                value.is_finite()
                                    && lower.is_finite()
                                    && *value >= lower
                                    && *value - lower <= tolerance
                            })
                    })
                    .collect();
                if !group.is_empty() && !groups.contains(&group) {
                    groups.push(group);
                }
            }
        }
    }
    let largest = groups.iter().map(Vec::len).max().unwrap_or(0);
    let winners: Vec<_> = groups.iter().filter(|g| g.len() == largest).collect();
    let winner = (largest >= 2 && winners.len() == 1).then(|| winners[0]);
    for i in candidates {
        scores[i].status = match winner {
            Some(group) if group.contains(&i) => ChunkStatus::Accepted,
            Some(_) => ChunkStatus::Different,
            None => ChunkStatus::Pending,
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Collect,
    Complete,
    Restart,
}

#[derive(Clone, Copy, Debug)]
pub struct Uncertainty {
    pub chunks: usize,
    pub mean_ms: f64,
    pub half_width_ms: f64,
}

/// Nominal two-sided 95% Student-t interval for equally weighted chunk means.
/// Treats chunks as independent; adaptive stopping/selection makes this a
/// precision heuristic, not a coverage guarantee for the selected result.
pub fn uncertainty(values: &[f64]) -> Option<Uncertainty> {
    if values.len() < 3 || values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let mean_ms = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| (value - mean_ms).powi(2))
        .sum::<f64>()
        / (values.len() - 1) as f64;
    // Upper bounds for t_(0.975, df); grouping larger df uses the lower df,
    // conservatively rounding up. All configured chunk counts are <= 40.
    let critical = match values.len() - 1 {
        2 => 4.303,
        3 => 3.183,
        4 => 2.777,
        5 => 2.571,
        6 => 2.447,
        7 => 2.365,
        8 => 2.307,
        9 => 2.263,
        10..=14 => 2.229,
        15..=19 => 2.132,
        20..=29 => 2.086,
        _ => 2.046,
    };
    Some(Uncertainty {
        chunks: values.len(),
        mean_ms,
        half_width_ms: critical * (variance / values.len() as f64).sqrt(),
    })
}

pub fn decision(scores: &[ChunkScore], options: QualityOptions) -> Decision {
    let accepted = scores
        .iter()
        .filter(|s| s.status == ChunkStatus::Accepted)
        .count();
    let candidates = scores.iter().filter(|s| s.status.is_candidate()).count();
    let rejected = scores.len() - candidates;
    let limit = options.chunks + options.extra_chunks;
    if scores
        .iter()
        .any(|score| score.status == ChunkStatus::InjectionTiming)
        || rejected >= options.bad_chunks
        || candidates > limit
        || scores.len() > limit + options.bad_chunks
    {
        Decision::Restart
    } else if accepted >= options.chunks {
        Decision::Complete
    } else if candidates >= limit {
        Decision::Restart
    } else {
        Decision::Collect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scores(values: &[f64]) -> Vec<ChunkScore> {
        values
            .iter()
            .map(|&v| ChunkScore {
                latencies_ms: vec![v],
                delivery_pct: None,
                status: ChunkStatus::Pending,
            })
            .collect()
    }

    #[test]
    fn uncertainty_uses_chunks_and_preserves_high_but_consistent_latency() {
        let stable = uncertainty(&[200.0; 7]).unwrap();
        assert_eq!(stable.mean_ms, 200.0);
        assert_eq!(stable.half_width_ms, 0.0);
        let variable = uncertainty(&[8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0]).unwrap();
        assert_eq!(variable.chunks, 7);
        assert_eq!(variable.mean_ms, 11.0);
        assert!((variable.half_width_ms - 1.998).abs() < 0.001);
        assert!(uncertainty(&[1.0, 2.0]).is_none());
        assert!(uncertainty(&[1.0, 2.0, f64::NAN]).is_none());
    }

    #[test]
    fn delivery_disagreement_requests_more_data_despite_stable_latency() {
        // Isolate a delivery change while latency stays within its own budget.
        let mut chunks = scores(&[100.0, 101.0, 102.0, 103.0]);
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Accepted));
        for (chunk, delivery) in chunks.iter_mut().zip([49.4, 49.6, 35.8, 36.4]) {
            chunk.delivery_pct = Some(delivery);
        }
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
        assert_eq!(
            decision(&chunks, QualityOptions::default()),
            Decision::Collect
        );
    }

    #[test]
    fn latency_and_delivery_have_independent_inclusive_tolerances() {
        let mut chunks = scores(&[100.0, 108.0]);
        chunks[0].delivery_pct = Some(40.0);
        chunks[1].delivery_pct = Some(50.0);
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Accepted));
        chunks[1].delivery_pct = Some(51.0);
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
        let options = QualityOptions {
            delivery_threshold_pct: 11,
            ..QualityOptions::default()
        };
        classify(&mut chunks, options);
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Accepted));
        chunks[1].latencies_ms[0] = 109.0;
        classify(&mut chunks, options);
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
    }

    #[test]
    fn consistent_low_delivery_is_accepted_without_preferring_high_rates() {
        let mut chunks = scores(&[100.0; 7]);
        for chunk in &mut chunks {
            chunk.delivery_pct = Some(20.0);
        }
        classify(&mut chunks, QualityOptions::default());
        assert_eq!(
            decision(&chunks, QualityOptions::default()),
            Decision::Complete
        );
    }

    #[test]
    fn disagreement_needs_a_third_chunk_and_does_not_prefer_fast_results() {
        for (values, rejected) in [([150.0, 195.0, 152.0], 1), ([150.0, 195.0, 194.0], 0)] {
            let mut chunks = scores(&values[..2]);
            classify(&mut chunks, QualityOptions::default());
            assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
            assert_eq!(
                decision(&chunks, QualityOptions::default()),
                Decision::Collect
            );
            chunks.push(scores(&values[2..]).remove(0));
            classify(&mut chunks, QualityOptions::default());
            assert_eq!(chunks[rejected].status, ChunkStatus::Different);
            assert_eq!(
                chunks
                    .iter()
                    .filter(|c| c.status == ChunkStatus::Accepted)
                    .count(),
                2
            );
        }
    }

    #[test]
    fn ties_and_gradual_drift_cannot_form_a_false_consensus() {
        for values in [
            &[100.0, 107.0, 200.0, 207.0][..],
            &[100.0, 130.0, 160.0][..],
        ] {
            let mut chunks = scores(values);
            classify(&mut chunks, QualityOptions::default());
            assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
            assert_eq!(
                decision(&chunks, QualityOptions::default()),
                Decision::Collect
            );
        }
    }

    #[test]
    fn persistent_disagreement_uses_the_full_valid_chunk_budget() {
        let options = QualityOptions {
            chunks: 7,
            extra_chunks: 14,
            ..QualityOptions::default()
        };
        let mut chunks = Vec::new();
        for index in 0..21 {
            chunks.push(scores(&[index as f64 * 20.0]).remove(0));
            classify(&mut chunks, options);
            assert_eq!(
                decision(&chunks, options),
                if index < 20 {
                    Decision::Collect
                } else {
                    Decision::Restart
                }
            );
        }
    }

    #[test]
    fn health_failures_are_not_rehabilitated_and_bad_threshold_precedes_completion() {
        let mut chunks = scores(&[100.0; 9]);
        chunks[0].status = ChunkStatus::TargetDisturbed;
        chunks[1].status = ChunkStatus::StaleVideo;
        classify(&mut chunks, QualityOptions::default());
        assert_eq!(chunks[0].status, ChunkStatus::TargetDisturbed);
        assert_eq!(
            decision(&chunks, QualityOptions::default()),
            Decision::Restart
        );
        chunks.remove(1);
        assert_eq!(
            decision(&chunks, QualityOptions::default()),
            Decision::Complete
        );
    }

    #[test]
    fn all_measurements_must_agree_and_threshold_is_inclusive() {
        let mut chunks = scores(&[100.0, 108.0]);
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Accepted));
        chunks[0].latencies_ms.push(100.0);
        chunks[1].latencies_ms.push(200.0);
        classify(&mut chunks, QualityOptions::default());
        assert!(chunks.iter().all(|c| c.status == ChunkStatus::Pending));
    }
}
