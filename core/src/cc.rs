//! FerryCC: a small BBR-style controller for quinn, written for LANs and Wi-Fi.
//!
//! Model: window = gain x (max delivery rate) x (min RTT) + (ACK aggregation allowance).
//! - Startup doubles the window each round until the delivery rate stops growing.
//! - Random loss (Wi-Fi) is ignored; only a round losing > LOSS_THRESH of its packets
//!   (our own queue overflowing) shrinks the bandwidth estimate.
//! - quinn paces at 1.25 x window / smoothed RTT, so pacing follows the window.
//!
//! Why the aggregation allowance (v2): on real Wi-Fi the ACK clock runs at about twice the
//! minimum RTT even with no queue and no loss: the AP and the receiver batch frames and
//! ACKs (A-MPDU, block-ack, TXOP). Measured on a school network: min RTT 4.3 ms, smoothed
//! RTT 8-10 ms. A window of 2 x rate x min RTT then carries only about 1 x rate per real
//! RTT: the sender can never deliver more than its own estimate, so the estimate can never
//! grow, and it stays wherever startup left it (7-8 MB/s, while 6 TCP flows got 15).
//! BBR solves the same problem with "extra_acked": measure how many bytes arrive in ACK
//! bursts beyond what the estimated rate explains, and add that much to the window.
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
    /// ACK aggregation allowance included in `window`.
    pub extra: AtomicU64,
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
    rate: AtomicU64::new(0), min_rtt_us: AtomicU64::new(0), window: AtomicU64::new(0), extra: AtomicU64::new(0),
    in_flight: AtomicU64::new(0), startup: AtomicBool::new(true), acks: AtomicU64::new(0), limited: AtomicU64::new(0),
    heavy_loss: AtomicU64::new(0),
};

const LOSS_THRESH: f64 = 0.08;
const RATE_ROUNDS: usize = 10;
const MIN_RTT_WINDOW: Duration = Duration::from_secs(10);
const GAINS: [f64; 8] = [2.5, 1.5, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0];
/// The aggregation allowance never exceeds this much time at the estimated rate (as in BBR).
const EXTRA_CAP: Duration = Duration::from_millis(100);

#[derive(Clone, Debug)]
pub struct FerryCcConfig {
    pub initial_window: u64,
    /// v2: add the ACK aggregation allowance. false = the original FerryCC (v1), for A/B tests.
    pub aggregation: bool,
}

impl Default for FerryCcConfig {
    fn default() -> Self {
        Self { initial_window: 128 * 1024, aggregation: true }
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
    aggregation: bool,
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
    // ACK aggregation: bytes acknowledged since `epoch_start` beyond rate x elapsed
    batch_acked: u64,
    epoch_start: Instant,
    epoch_acked: u64,
    round_extra: u64,
    extras: VecDeque<u64>,
}

impl FerryCc {
    fn new(c: &FerryCcConfig, now: Instant, mtu: u16) -> Self {
        Self {
            mtu: mtu as u64, initial: c.initial_window, aggregation: c.aggregation, startup: true,
            startup_window: c.initial_window, window: c.initial_window, delivered: 0, samples: VecDeque::new(),
            round_start: now, round_rate: 0.0, round_acked: 0, round_lost: 0, rates: VecDeque::new(), plateau: 0,
            best_startup: 0.0, cycle: 0, min_rtt: Duration::MAX, min_rtt_at: now, srtt: Duration::from_millis(100),
            batch_acked: 0, epoch_start: now, epoch_acked: 0, round_extra: 0, extras: VecDeque::new(),
        }
    }
    fn max_rate(&self) -> f64 {
        self.rates.iter().cloned().fold(self.round_rate, f64::max)
    }
    fn max_extra(&self) -> u64 {
        self.extras.iter().cloned().fold(self.round_extra, u64::max)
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
        let extra = if self.aggregation { self.max_extra() } else { 0 };
        self.window = ((bdp * GAINS[self.cycle]) as u64 + extra).max(self.min_window());
    }
    /// BBR's extra_acked: in an "ACK epoch" the bytes acknowledged should match rate x time.
    /// Whatever arrives beyond that came in a burst the window must be able to cover.
    fn update_aggregation(&mut self, now: Instant, acked: u64) {
        let rate = self.max_rate();
        if !self.aggregation || self.startup || rate <= 0.0 {
            self.epoch_start = now;
            self.epoch_acked = 0;
            return;
        }
        let mut expected = rate * now.duration_since(self.epoch_start).as_secs_f64();
        let cap = (rate * EXTRA_CAP.as_secs_f64()) as u64;
        // ACKs fell behind the rate (or the epoch grew huge): start a new epoch here.
        if self.epoch_acked as f64 <= expected || self.epoch_acked + acked > cap.saturating_mul(4) {
            self.epoch_start = now;
            self.epoch_acked = 0;
            expected = 0.0;
        }
        self.epoch_acked += acked;
        let extra = (self.epoch_acked as f64 - expected).max(0.0) as u64;
        self.round_extra = self.round_extra.max(extra.min(cap));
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
        self.extras.push_back(self.round_extra);
        while self.extras.len() > RATE_ROUNDS {
            self.extras.pop_front();
        }
        self.round_extra = 0;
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
    fn publish(&self) {
        PROBE.rate.store(self.max_rate() as u64, Relaxed);
        PROBE.min_rtt_us.store(if self.min_rtt == Duration::MAX { 0 } else { self.min_rtt.as_micros() as u64 }, Relaxed);
        PROBE.window.store(self.window, Relaxed);
        PROBE.extra.store(if self.aggregation && !self.startup { self.max_extra() } else { 0 }, Relaxed);
        PROBE.startup.store(self.startup, Relaxed);
    }
}

impl Controller for FerryCc {
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.ack(now, sent, bytes, app_limited, rtt.get());
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, _largest: Option<u64>) {
        self.end_acks(now, in_flight, app_limited);
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
        self.congestion(now, sent, persistent, lost);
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

impl FerryCc {
    fn ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, srtt: Duration) {
        self.srtt = srtt;
        let sample = now.saturating_duration_since(sent);
        if sample < self.min_rtt || now.duration_since(self.min_rtt_at) > MIN_RTT_WINDOW {
            self.min_rtt = sample.max(Duration::from_micros(50));
            self.min_rtt_at = now;
        }
        self.delivered += bytes;
        self.round_acked += bytes;
        self.batch_acked += bytes;
        if self.startup && !app_limited {
            self.startup_window += bytes; // slow-start style doubling per round
        }
    }

    fn end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool) {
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
        let acked = std::mem::take(&mut self.batch_acked);
        self.update_aggregation(now, acked);
        self.maybe_end_round(now);
        self.recompute();
        self.publish();
    }

    fn congestion(&mut self, now: Instant, _sent: Instant, persistent: bool, lost: u64) {
        self.round_lost += lost;
        if persistent {
            // Path went away (outage): start over, but quickly.
            self.startup = true;
            self.startup_window = self.initial;
            self.best_startup = 0.0;
            self.plateau = 0;
            self.rates.clear();
            self.samples.clear();
            self.extras.clear();
            self.round_extra = 0;
            self.min_rtt = Duration::MAX;
        }
        self.maybe_end_round(now);
        self.recompute();
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wi-Fi-like ACK clock: the link delivers `link` bytes/s, but ACKs come back in bursts
    /// every `burst` (aggregation), and each packet's RTT is min_rtt plus the wait for its burst.
    /// Returns the delivery rate the controller settles at.
    fn settle(aggregation: bool, link: f64, min_rtt: Duration, burst: Duration) -> f64 {
        let cfg = Arc::new(FerryCcConfig { initial_window: 128 * 1024, aggregation });
        let t0 = Instant::now();
        let mut cc = FerryCc::new(&cfg, t0, 1452);
        let mut srtt = Duration::from_millis(20);
        let mtu = 1452u64;
        // Packets in flight: (sent time, bytes). Link serializes at `link`; ACKs wait for the next burst.
        let mut flight: VecDeque<(Instant, Instant)> = VecDeque::new(); // (sent, delivered_at_link)
        let mut in_flight = 0u64;
        let mut link_free = t0;
        let mut now = t0;
        let step = Duration::from_micros(100);
        let mut delivered_after_warmup = 0u64;
        let warm = Duration::from_secs(3);
        let end = Duration::from_secs(8);
        let mut next_burst = t0 + burst;
        let mut tokens = 0.0f64;
        let mut last = t0;
        while now.duration_since(t0) < end {
            // pacing like quinn: 1.25 x window / srtt
            let dt = now.duration_since(last).as_secs_f64();
            last = now;
            let w = cc.window();
            tokens = (tokens + w as f64 * 1.25 * dt / srtt.as_secs_f64()).min(w as f64);
            while in_flight + mtu <= w && tokens >= mtu as f64 {
                tokens -= mtu as f64;
                let start = link_free.max(now);
                let done = start + Duration::from_secs_f64(mtu as f64 / link);
                link_free = done;
                flight.push_back((now, done + min_rtt));
                in_flight += mtu;
            }
            if now >= next_burst {
                let mut any = false;
                while let Some(&(sent, ready)) = flight.front() {
                    if ready > now {
                        break;
                    }
                    flight.pop_front();
                    in_flight -= mtu;
                    srtt = srtt.mul_f64(0.875) + now.duration_since(sent).mul_f64(0.125);
                    cc.ack(now, sent, mtu, false, srtt);
                    if now.duration_since(t0) > warm {
                        delivered_after_warmup += mtu;
                    }
                    any = true;
                }
                if any {
                    cc.end_acks(now, in_flight, false);
                }
                next_burst += burst;
            }
            now += step;
        }
        eprintln!("  (aggregation={aggregation}, bursts {:?}: final smoothed RTT {:.1} ms, window {} KB)", burst, srtt.as_secs_f64() * 1e3, cc.window() / 1024);
        delivered_after_warmup as f64 / (end - warm).as_secs_f64()
    }

    /// The longer Wi-Fi holds ACKs back, the further v1 falls below the link rate (it settles
    /// at about window / smoothed RTT and cannot probe past it); v2 fills the link throughout.
    /// Measured on 2026-12-15 on real Wi-Fi: smoothed RTT ~2x min RTT, v1 at about half of TCP,
    /// which is the 8 ms row here.
    #[test]
    fn aggregation_lets_wifi_reach_link_rate() {
        let link = 25e6;
        let min_rtt = Duration::from_millis(4);
        for burst_ms in [2u64, 4, 8, 12, 16] {
            let burst = Duration::from_millis(burst_ms);
            let v1 = settle(false, link, min_rtt, burst);
            let v2 = settle(true, link, min_rtt, burst);
            eprintln!("ACK bursts every {burst_ms:>2} ms: v1 {:5.1} MB/s, v2 {:5.1} MB/s (link {:.1})", v1 / 1e6, v2 / 1e6, link / 1e6);
            assert!(v2 > 0.95 * link, "v2 should fill the link with {burst_ms} ms bursts: {v2}");
        }
        assert!(settle(false, link, min_rtt, Duration::from_millis(8)) < 0.7 * link, "the v1 failure this fixes");
    }
}
