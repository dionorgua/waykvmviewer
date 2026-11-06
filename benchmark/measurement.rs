//! Sequential submission-to-observation trials on the host's monotonic clock.

use crate::{capture::Observation, color_window::Color};
use std::{
    io,
    time::{Duration, Instant},
};

const TRANSITION_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
enum Phase {
    WaitingForCapture,
    NeedBlack,
    WaitingBlack { submitted_at: Instant },
    HoldingBlack { until: Instant },
    NeedRed,
    WaitingRed { submitted_at: Instant },
    Finished(Finish),
}

#[derive(Clone, Copy, Debug)]
enum Finish {
    Complete,
    BlackTimeout,
}

pub struct Measurement {
    planned: usize,
    attempted: usize,
    timeouts: usize,
    samples: Vec<Duration>,
    phase: Phase,
    size: Option<(u32, u32)>,
}

impl Measurement {
    pub fn new(trials: usize) -> Self {
        Self {
            planned: trials,
            attempted: 0,
            timeouts: 0,
            samples: Vec::with_capacity(trials),
            phase: Phase::WaitingForCapture,
            size: None,
        }
    }

    pub fn desired_color(&self) -> Option<Color> {
        match self.phase {
            Phase::NeedBlack => Some(Color::Black),
            Phase::NeedRed => Some(Color::Red),
            _ => None,
        }
    }

    /// The driver calls this only after submit_pending() actually committed.
    /// Resizes/repeated commits must not restart an outstanding measurement.
    pub fn submitted(&mut self, color: Color, submitted_at: Instant) {
        self.phase = match (self.phase, color) {
            (Phase::NeedBlack, Color::Black) => Phase::WaitingBlack { submitted_at },
            (Phase::NeedRed, Color::Red) => Phase::WaitingRed { submitted_at },
            _ => self.phase,
        };
    }

    pub fn observe(&mut self, observation: &Observation) -> io::Result<()> {
        if self.size.is_some_and(|size| size != observation.size) {
            return Err(io::Error::other(
                "Capture size changed during measurement; rerun with stable window geometry",
            ));
        }
        self.size = Some(observation.size);
        // Judge late observations by their callback timestamp, not by when the
        // UI thread happens to drain the queue. Old queued frames cannot match.
        self.advance(observation.arrived_at);
        match self.phase {
            Phase::WaitingForCapture => self.phase = Phase::NeedBlack,
            Phase::WaitingBlack { submitted_at }
                if observation.arrived_at >= submitted_at
                    && observation.color == Some(Color::Black) =>
            {
                self.phase = Phase::HoldingBlack {
                    until: observation.arrived_at + jitter_delay(self.attempted),
                };
            }
            Phase::HoldingBlack { .. } if observation.color == Some(Color::Red) => {
                return Err(io::Error::other(
                    "Captured red while holding black; select the helper window and keep its content stable",
                ));
            }
            Phase::WaitingRed { submitted_at }
                if observation.arrived_at >= submitted_at
                    && observation.color == Some(Color::Red) =>
            {
                let latency = observation.arrived_at.duration_since(submitted_at);
                println!(
                    "trial={} latency_ms={:.3}",
                    self.attempted + 1,
                    latency.as_secs_f64() * 1000.0
                );
                self.samples.push(latency);
                self.finish_attempt();
            }
            _ => {}
        }
        Ok(())
    }

    pub fn advance(&mut self, now: Instant) {
        match self.phase {
            Phase::HoldingBlack { until } if now >= until => self.phase = Phase::NeedRed,
            Phase::WaitingRed { submitted_at } if now > submitted_at + TRANSITION_TIMEOUT => {
                println!("trial={} timeout phase=red", self.attempted + 1);
                self.timeouts += 1;
                self.finish_attempt();
            }
            Phase::WaitingBlack { submitted_at } if now > submitted_at + TRANSITION_TIMEOUT => {
                println!(
                    "trial={} timeout phase=black; stopping because capture did not confirm reset",
                    self.attempted + 1
                );
                self.attempted += 1;
                self.timeouts += 1;
                self.phase = Phase::Finished(Finish::BlackTimeout);
            }
            _ => {}
        }
    }

    fn finish_attempt(&mut self) {
        self.attempted += 1;
        self.phase = if self.attempted == self.planned {
            Phase::Finished(Finish::Complete)
        } else {
            Phase::NeedBlack
        };
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::HoldingBlack { until } => Some(until),
            Phase::WaitingBlack { submitted_at } | Phase::WaitingRed { submitted_at } => {
                Some(submitted_at + TRANSITION_TIMEOUT)
            }
            _ => None,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, Phase::Finished(_))
    }

    pub fn print_summary(&self) {
        let status = match self.phase {
            Phase::Finished(Finish::Complete) => "complete",
            Phase::Finished(Finish::BlackTimeout) => "black_timeout",
            _ => "interrupted",
        };
        print_summary(
            status,
            self.planned,
            self.attempted,
            self.timeouts,
            &self.samples,
        );
    }
}

/// Inter-trial hold with phase dithering (0..=20 ms)
/// so stimuli do not lock to a fixed VSync cadence or display frame boundary.
pub fn jitter_delay(attempt: usize) -> Duration {
    let base_ms = 150 + (attempt as u64 * 137) % 350;
    Duration::from_millis(base_ms) + phase_jitter_delay()
}

/// Cover a full 50/60 Hz refresh period, independently at each stimulus.
pub fn phase_jitter_delay() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let dither_us = nanos.wrapping_mul(2_654_435_761) % 20_001;
    Duration::from_micros(u64::from(dither_us))
}

#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub min: f64,
    pub mean: f64,
    pub median: f64,
    pub p95: f64,
    pub max: f64,
}

impl Stats {
    pub fn from_values(values: &[f64]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let middle = sorted.len() / 2;
        let median = if sorted.len().is_multiple_of(2) {
            (sorted[middle - 1] + sorted[middle]) / 2.0
        } else {
            sorted[middle]
        };
        let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
        let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
        Some(Self {
            min: sorted[0],
            mean,
            median,
            p95,
            max: sorted[sorted.len() - 1],
        })
    }

    pub fn from_durations_ms(samples: &[Duration]) -> Option<Self> {
        let values: Vec<_> = samples
            .iter()
            .map(|sample| sample.as_secs_f64() * 1000.0)
            .collect();
        Self::from_values(&values)
    }
}

fn print_summary(
    status: &str,
    planned: usize,
    attempted: usize,
    timeouts: usize,
    samples: &[Duration],
) {
    print_summary_labeled("summary", status, planned, attempted, timeouts, samples);
}

pub fn print_summary_labeled(
    label: &str,
    status: &str,
    planned: usize,
    attempted: usize,
    timeouts: usize,
    samples: &[Duration],
) {
    print!(
        "{label} status={status} planned={planned} attempted={attempted} successful={} timeouts={timeouts}",
        samples.len()
    );
    match Stats::from_durations_ms(samples) {
        None => println!(" mean_ms=n/a median_ms=n/a p95_ms=n/a"),
        Some(stats) => println!(
            " mean_ms={:.3} median_ms={:.3} p95_ms={:.3}",
            stats.mean, stats.median, stats.p95
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(at: Instant, color: Color) -> Observation {
        Observation {
            arrived_at: at,
            size: (640, 360),
            color: Some(color),
        }
    }

    #[test]
    fn correlates_only_fresh_frames_and_keeps_the_original_red_submission_time() {
        let now = Instant::now();
        let mut measurement = Measurement::new(1);
        measurement.observe(&observation(now, Color::Red)).unwrap();
        measurement.submitted(Color::Black, now + Duration::from_millis(1));
        measurement
            .observe(&observation(now, Color::Black))
            .unwrap();
        assert!(matches!(measurement.phase, Phase::WaitingBlack { .. }));
        measurement
            .observe(&observation(now + Duration::from_millis(10), Color::Black))
            .unwrap();
        let hold_deadline = measurement.deadline().unwrap();
        measurement.advance(hold_deadline - Duration::from_nanos(1));
        assert_eq!(measurement.desired_color(), None);
        measurement.advance(hold_deadline);
        assert_eq!(measurement.desired_color(), Some(Color::Red));
        let submitted_at = hold_deadline + Duration::from_millis(1);
        measurement.submitted(Color::Red, submitted_at);
        measurement.submitted(Color::Red, submitted_at + Duration::from_millis(4));
        measurement
            .observe(&observation(
                submitted_at + Duration::from_millis(9),
                Color::Red,
            ))
            .unwrap();
        assert_eq!(measurement.samples, [Duration::from_millis(9)]);
        assert!(measurement.is_finished());
    }

    #[test]
    fn late_red_is_a_timeout_and_a_black_timeout_stops_resynchronization() {
        let now = Instant::now();
        let mut measurement = Measurement::new(2);
        measurement.phase = Phase::WaitingRed { submitted_at: now };
        measurement
            .observe(&observation(now + Duration::from_secs(3), Color::Red))
            .unwrap();
        assert!(measurement.samples.is_empty());
        assert_eq!(measurement.timeouts, 1);
        assert_eq!(measurement.desired_color(), Some(Color::Black));
        measurement.submitted(Color::Black, now + Duration::from_secs(3));
        measurement.advance(now + Duration::from_secs(6));
        assert!(measurement.is_finished());
        assert_eq!(measurement.timeouts, 2);
    }

    #[test]
    fn jitter_delay_stays_within_expected_bounds_with_dither() {
        for attempt in 0..100 {
            let delay = jitter_delay(attempt);
            let millis = delay.as_millis();
            assert!(
                (150..=520).contains(&millis),
                "attempt {attempt} produced delay {millis}ms outside [150..=520]"
            );
        }
    }
}
