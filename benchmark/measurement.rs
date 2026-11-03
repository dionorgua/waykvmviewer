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

/// Deterministic 150..=499 ms inter-trial hold so stimuli do not lock to a fixed cadence.
pub fn jitter_delay(attempt: usize) -> Duration {
    Duration::from_millis(150 + (attempt as u64 * 137) % 350)
}

pub fn print_summary(
    status: &str,
    planned: usize,
    attempted: usize,
    timeouts: usize,
    samples: &[Duration],
) {
    print!(
        "summary status={status} planned={planned} attempted={attempted} successful={} timeouts={timeouts}",
        samples.len()
    );
    if samples.is_empty() {
        println!(" mean_ms=n/a median_ms=n/a p95_ms=n/a");
    } else {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let middle = sorted.len() / 2;
        let median = if sorted.len().is_multiple_of(2) {
            (ms(sorted[middle - 1]) + ms(sorted[middle])) / 2.0
        } else {
            ms(sorted[middle])
        };
        let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
        let mean = sorted.iter().map(|sample| ms(*sample)).sum::<f64>() / sorted.len() as f64;
        println!(
            " mean_ms={mean:.3} median_ms={median:.3} p95_ms={:.3}",
            ms(p95)
        );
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
        measurement.advance(now + Duration::from_millis(160));
        assert_eq!(measurement.desired_color(), Some(Color::Red));
        measurement.submitted(Color::Red, now + Duration::from_millis(161));
        measurement.submitted(Color::Red, now + Duration::from_millis(165));
        measurement
            .observe(&observation(now + Duration::from_millis(170), Color::Red))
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
}
