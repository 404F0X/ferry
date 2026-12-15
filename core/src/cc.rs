//! FerryCC: a small BBR-style controller for quinn, written for LANs and Wi-Fi.
//!
//! Model: window = gain x (max delivery rate) x (min RTT).
//! - Startup doubles the window each round until the delivery rate stops growing.
//! - Random loss (Wi-Fi) is ignored; only a round losing > LOSS_THRESH of its packets
//!   (our own queue overflowing) shrinks the bandwidth estimate.
//! - quinn paces at 1.25 x window / smoothed RTT, so pacing follows the window.
use quinn::congestion::{Controller, ControllerFactory};
use quinn_proto::RttEstimator;
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the most recently active FerryCC believes, for the sender's once-a-second trace.
/// Process-wide: files are sent one at a time, so this is the current transfer's controller.
pub struct Probe {
    /// Max delivery rate estimate, bytes/s.
    pub rate: AtomicU64,
    pub min_rtt_us: AtomicU64,
    pub window: AtomicU64,
    pub in_flight: AtomicU64,
    pub startup: AtomicBool,
    /// ACK batches seen, and how many of them arrived while the sender was not app-limited
    /// (it had data but the window or pacing held it back).
    pub acks: AtomicU64,
    pub limited: AtomicU64,
    /// Rounds that lost more than LOSS_THRESH and cut the rate estimate.
    pub heavy_loss: AtomicU64,
}

pub static PROBE: Probe = Probe {
    rate: AtomicU64::new(0), min_rtt_us: AtomicU64::new(0), window: AtomicU64::new(0), in_flight: AtomicU64::new(0),
    startup: AtomicBool::new(true), acks: AtomicU64::new(0), limited: AtomicU64::new(0), heavy_loss: AtomicU64::new(0),
};

const LOSS_THRESH: f64 = 0.08;
const RATE_ROUNDS: usize = 10;
const MIN_RTT_WINDOW: Duration = Duration::from_secs(10);
const GAINS: [f64; 8] = [2.5, 1.5, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0];

#[derive(Clone, Debug)]
pub struct FerryCcConfig {
    pub initial_window: u64,
}

impl Default for FerryCcConfig {
    fn default() -> Self {
        Self { initial_window: 128 * 1024 }
    }
}

impl ControllerFactory for FerryCcConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(FerryCc::new(&self, now, mtu))
    }
}

#[derive(Clone)]
pub struct FerryCc {
    mtu: u64,
    initial: u64,
    startup: bool,
    startup_window: u64,
    window: u64,
    // delivery-rate estimation
    delivered: u64,
    samples: VecDeque<(Instant, u64)>,
    round_start: Instant,
    round_rate: f64,
    round_acked: u64,
    round_lost: u64,
    rates: VecDeque<f64>,
    plateau: u32,
    best_startup: f64,
    cycle: usize,
    // min RTT over a sliding window
    min_rtt: Duration,
    min_rtt_at: Instant,
    srtt: Duration,
}

impl FerryCc {
    fn new(c: &FerryCcConfig, now: Instant, mtu: u16) -> Self {
        Self {
            mtu: mtu as u64, initial: c.initial_window, startup: true, startup_window: c.initial_window,
            window: c.initial_window, delivered: 0, samples: VecDeque::new(), round_start: now, round_rate: 0.0,
            round_acked: 0, round_lost: 0, rates: VecDeque::new(), plateau: 0, best_startup: 0.0, cycle: 0,
            min_rtt: Duration::MAX, min_rtt_at: now, srtt: Duration::from_millis(100),
        }
    }
    fn max_rate(&self) -> f64 {
        self.rates.iter().cloned().fold(self.round_rate, f64::max)
    }
    fn min_window(&self) -> u64 {
        8 * self.mtu
    }
    fn recompute(&mut self) {
        let rate = self.max_rate();
        if self.startup || rate <= 0.0 || self.min_rtt == Duration::MAX {
            self.window = self.startup_window.max(self.min_window());
            return;
        }
        let bdp = rate * self.min_rtt.as_secs_f64();
        self.window = ((bdp * GAINS[self.cycle]) as u64).max(self.min_window());
    }
    fn publish(&self) {
        PROBE.rate.store(self.max_rate() as u64, Relaxed);
        PROBE.min_rtt_us.store(if self.min_rtt == Duration::MAX { 0 } else { self.min_rtt.as_micros() as u64 }, Relaxed);
        PROBE.window.store(self.window, Relaxed);
        PROBE.startup.store(self.startup, Relaxed);
    }
    fn end_round(&mut self, now: Instant) {
        let total = self.round_acked + self.round_lost;
        let heavy_loss = total > 20 * self.mtu && self.round_lost as f64 > LOSS_THRESH * total as f64;
        if self.round_rate > 0.0 {
            self.rates.push_back(self.round_rate);
            while self.rates.len() > RATE_ROUNDS {
                self.rates.pop_front();
            }
        }
        if heavy_loss {
            PROBE.heavy_loss.fetch_add(1, Relaxed);
            // We overfilled a queue: drop the estimate, leave startup.
            for r in self.rates.iter_mut() {
                *r *= 0.85;
            }
            self.startup = false;
        }
        if self.startup {
            if self.round_rate > self.best_startup * 1.25 {
                self.best_startup = self.round_rate;
                self.plateau = 0;
            } else if self.round_rate > 0.0 {
                self.plateau += 1;
                if self.plateau >= 3 {
                    self.startup = false;
                }
            }
        } else {
            self.cycle = (self.cycle + 1) % GAINS.len();
        }
        self.round_rate = 0.0;
        self.round_acked = 0;
        self.round_lost = 0;
        self.round_start = now;
        self.recompute();
    }
    fn maybe_end_round(&mut self, now: Instant) {
        let len = self.srtt.max(Duration::from_millis(2));
        if now.duration_since(self.round_start) >= len {
            self.end_round(now);
        }
    }
}

impl Controller for FerryCc {
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.srtt = rtt.get();
        let sample = now.saturating_duration_since(sent);
        if sample < self.min_rtt || now.duration_since(self.min_rtt_at) > MIN_RTT_WINDOW {
            self.min_rtt = sample.max(Duration::from_micros(50));
            self.min_rtt_at = now;
        }
        self.delivered += bytes;
        self.round_acked += bytes;
        if self.startup && !app_limited {
            self.startup_window += bytes; // slow-start style doubling per round
        }
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, _largest: Option<u64>) {
        PROBE.acks.fetch_add(1, Relaxed);
        if !app_limited {
            PROBE.limited.fetch_add(1, Relaxed);
        }
        PROBE.in_flight.store(in_flight, Relaxed);
        self.samples.push_back((now, self.delivered));
        let span = self.srtt.max(Duration::from_millis(1));
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= span {
            self.samples.pop_front();
        }
        if let Some(&(t0, d0)) = self.samples.front() {
            let dt = now.duration_since(t0);
            if dt >= span / 2 && dt > Duration::ZERO {
                let r = (self.delivered - d0) as f64 / dt.as_secs_f64();
                // App-limited samples may only raise the estimate, never lower it.
                if !app_limited || r > self.round_rate {
                    self.round_rate = self.round_rate.max(r);
                }
            }
        }
        self.maybe_end_round(now);
        self.recompute();
        self.publish();
    }

    fn on_congestion_event(&mut self, now: Instant, _sent: Instant, persistent: bool, lost: u64) {
        self.round_lost += lost;
        if persistent {
            // Path went away (outage): start over, but quickly.
            self.startup = true;
            self.startup_window = self.initial;
            self.best_startup = 0.0;
            self.plateau = 0;
            self.rates.clear();
            self.samples.clear();
            self.min_rtt = Duration::MAX;
        }
        self.maybe_end_round(now);
        self.recompute();
        self.publish();
    }

    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = mtu as u64;
        self.recompute();
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.initial
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
