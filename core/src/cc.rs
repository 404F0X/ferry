//! FerryCC: a small BBR-style controller for quinn, written for LANs and Wi-Fi.
//!
//! Model: window = gain x (max delivery rate) x (min RTT) + (ACK aggregation allowance).
//! - Startup doubles the window each round until the delivery rate stops growing.
//! - Random loss (Wi-Fi) is ignored; only a round losing > LOSS_THRESH of its packets
//!   (our own queue overflowing) shrinks the bandwidth estimate.
//! - quinn paces at 1.25 x window / smoothed RTT, so pacing follows the window.
//!
//! History, all measured on the same school Wi-Fi (Windows -> iPad, 200 MB, 2026-12-15):
//! - v1: no aggregation allowance. Wi-Fi batches frames and ACKs, so the smoothed RTT runs at
//!   ~2x the minimum with no queue and no loss; a window of 2 x rate x min RTT then carries
//!   only ~1 x rate per real RTT, delivery never exceeds the estimate, and the estimate never
//!   grows. 7.7 MB/s vs 14.9 for 6 TCP flows.
//! - v2: + BBR's extra_acked. 17.4 MB/s vs TCP 20.1, but it overshot: the rate came from ACK
//!   arrival intervals only, so ACK bursts produced samples far above the link (75 MB/s on a
//!   ~20 MB/s path); the max filter kept them, the window grew to 1-2 MB, the queue to 30-80 ms
//!   RTT, and overflow losses cut the estimate again: a sawtooth.
//! - v3: rate samples as in BBR: bytes delivered between a packet's send and its ACK, divided
//!   by the longer of the send interval and the ACK interval (data cannot arrive faster than it
//!   was sent, however the ACKs bunch up). Aggregation allowance capped at AGG_CAP of data, and
//!   shrunk with the rate on heavy loss.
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
/// v2: allowance capped at this much time at the estimated rate (BBR's cap).
const AGG_CAP_V2: Duration = Duration::from_millis(100);
/// v3 paces at its own rate estimate, so a large allowance only lets it keep sending through
/// long ACK gaps (contention, stalls); it does not turn into a queue.
const AGG_CAP_V3: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V1,
    V2,
    V3,
}

#[derive(Clone, Debug)]
pub struct FerryCcConfig {
    pub initial_window: u64,
    pub version: Version,
}

impl Default for FerryCcConfig {
    fn default() -> Self {
        Self { initial_window: 128 * 1024, version: Version::V3 }
    }
}

impl ControllerFactory for FerryCcConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(FerryCc::new(&self, now, mtu))
    }
}

/// State of the connection when a packet (or a GSO batch) left: what BBR calls the rate sample.
#[derive(Clone, Copy)]
struct SentRec {
    sent: Instant,
    delivered: u64,
    delivered_time: Instant,
    first_sent: Instant,
}

#[derive(Clone)]
pub struct FerryCc {
    mtu: u64,
    initial: u64,
    version: Version,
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
    // v3 rate samples
    delivered_time: Instant,
    first_sent: Instant,
    sent_log: VecDeque<SentRec>,
    in_flight: u64,
    batch_rate: f64,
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
            mtu: mtu as u64, initial: c.initial_window, version: c.version, startup: true,
            startup_window: c.initial_window, window: c.initial_window, delivered: 0, samples: VecDeque::new(),
            round_start: now, round_rate: 0.0, round_acked: 0, round_lost: 0, rates: VecDeque::new(), plateau: 0,
            best_startup: 0.0, cycle: 0, delivered_time: now, first_sent: now, sent_log: VecDeque::new(), in_flight: 0,
            batch_rate: 0.0, min_rtt: Duration::MAX, min_rtt_at: now, srtt: Duration::from_millis(100),
            batch_acked: 0, epoch_start: now, epoch_acked: 0, round_extra: 0, extras: VecDeque::new(),
        }
    }
    fn aggregation(&self) -> bool {
        self.version != Version::V1
    }
    fn agg_cap(&self) -> Duration {
        if self.version == Version::V2 { AGG_CAP_V2 } else { AGG_CAP_V3 }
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
        let extra = if self.aggregation() { self.max_extra() } else { 0 };
        self.window = ((bdp * GAINS[self.cycle]) as u64 + extra).max(self.min_window());
    }
    /// BBR's extra_acked: in an "ACK epoch" the bytes acknowledged should match rate x time.
    /// Whatever arrives beyond that came in a burst the window must be able to cover.
    fn update_aggregation(&mut self, now: Instant, acked: u64) {
        let rate = self.max_rate();
        if !self.aggregation() || self.startup || rate <= 0.0 {
            self.epoch_start = now;
            self.epoch_acked = 0;
            return;
        }
        let mut expected = rate * now.duration_since(self.epoch_start).as_secs_f64();
        let cap = (rate * self.agg_cap().as_secs_f64()) as u64;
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
            if self.version == Version::V3 {
                // The allowance is bytes at that rate: it overfilled the queue too.
                for e in self.extras.iter_mut() {
                    *e = (*e as f64 * 0.85) as u64;
                }
                self.epoch_start = now;
                self.epoch_acked = 0;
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
    /// BBR pacing gains: probe up one round, drain the next, cruise at the estimate.
    pub(crate) fn pacing_rate(&self) -> Option<f64> {
        const PACE: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        let rate = self.max_rate();
        if self.version != Version::V3 || self.startup || rate <= 0.0 {
            return None;
        }
        Some(rate * PACE[self.cycle])
    }
    fn publish(&self) {
        PROBE.rate.store(self.max_rate() as u64, Relaxed);
        PROBE.min_rtt_us.store(if self.min_rtt == Duration::MAX { 0 } else { self.min_rtt.as_micros() as u64 }, Relaxed);
        PROBE.window.store(self.window, Relaxed);
        PROBE.extra.store(if self.aggregation() && !self.startup { self.max_extra() } else { 0 }, Relaxed);
        PROBE.startup.store(self.startup, Relaxed);
    }

    fn sent(&mut self, now: Instant, bytes: u64) {
        if self.version != Version::V3 {
            return;
        }
        if self.in_flight == 0 {
            // Nothing in flight: the next sample starts here, not at the last ACK before the idle gap.
            self.first_sent = now;
            self.delivered_time = now;
        }
        self.in_flight += bytes;
        if self.sent_log.back().is_some_and(|r| r.sent == now) {
            return; // same GSO batch / same instant: one record
        }
        self.sent_log.push_back(SentRec { sent: now, delivered: self.delivered, delivered_time: self.delivered_time, first_sent: self.first_sent });
        while self.sent_log.len() > 1 << 16 {
            self.sent_log.pop_front();
        }
    }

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
        self.in_flight = self.in_flight.saturating_sub(bytes);
        if self.startup && !app_limited {
            self.startup_window += bytes; // slow-start style doubling per round
        }
        if self.version == Version::V3 {
            // Records older than this packet were acknowledged or lost already.
            while self.sent_log.front().is_some_and(|r| r.sent < sent) {
                self.sent_log.pop_front();
            }
            if let Some(p) = self.sent_log.front().copied().filter(|r| r.sent == sent) {
                self.delivered_time = now;
                self.first_sent = sent;
                let send_elapsed = sent.saturating_duration_since(p.first_sent);
                let ack_elapsed = now.saturating_duration_since(p.delivered_time);
                let interval = send_elapsed.max(ack_elapsed);
                // Shorter than a min RTT: too few packets to say anything about the rate.
                if interval > Duration::ZERO && (self.min_rtt == Duration::MAX || interval >= self.min_rtt) {
                    let r = (self.delivered - p.delivered) as f64 / interval.as_secs_f64();
                    self.batch_rate = self.batch_rate.max(r);
                }
            } else {
                self.delivered_time = now;
            }
        }
    }

    fn end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool) {
        PROBE.acks.fetch_add(1, Relaxed);
        if !app_limited {
            PROBE.limited.fetch_add(1, Relaxed);
        }
        PROBE.in_flight.store(in_flight, Relaxed);
        self.in_flight = in_flight;
        if self.version == Version::V3 {
            let r = std::mem::take(&mut self.batch_rate);
            // App-limited samples may only raise the estimate, never lower it.
            if r > 0.0 && (!app_limited || r > self.round_rate) {
                self.round_rate = self.round_rate.max(r);
            }
        } else {
            self.samples.push_back((now, self.delivered));
            let span = self.srtt.max(Duration::from_millis(1));
            while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= span {
                self.samples.pop_front();
            }
            if let Some(&(t0, d0)) = self.samples.front() {
                let dt = now.duration_since(t0);
                if dt >= span / 2 && dt > Duration::ZERO {
                    let r = (self.delivered - d0) as f64 / dt.as_secs_f64();
                    if !app_limited || r > self.round_rate {
                        self.round_rate = self.round_rate.max(r);
                    }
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
        self.in_flight = self.in_flight.saturating_sub(lost);
        if persistent {
            // Path went away (outage): start over, but quickly.
            self.startup = true;
            self.startup_window = self.initial;
            self.best_startup = 0.0;
            self.plateau = 0;
            self.rates.clear();
            self.samples.clear();
            self.sent_log.clear();
            self.extras.clear();
            self.round_extra = 0;
            self.min_rtt = Duration::MAX;
        }
        self.maybe_end_round(now);
        self.recompute();
        self.publish();
    }
}

impl Controller for FerryCc {
    fn on_sent(&mut self, now: Instant, bytes: u64, _last_packet_number: u64) {
        self.sent(now, bytes);
    }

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

    fn pacing_rate(&self) -> Option<u64> {
        FerryCc::pacing_rate(self).map(|r| r as u64)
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

/// A Wi-Fi-like path for testing controllers without a radio: a bottleneck with a finite
/// drop-tail buffer and jittery service, ACKs released in bursts at random intervals,
/// quinn-style pacing (1.25 x window / smoothed RTT) and loss detection (a lost packet is
/// declared when a later one is acknowledged).
#[cfg(test)]
pub(crate) mod sim {
    use super::*;

    pub struct Path {
        /// Bottleneck rate, bytes/s.
        pub link: f64,
        pub min_rtt: Duration,
        /// Mean interval at which ACKs are released (uniform in 0.25x..1.75x).
        pub burst: Duration,
        /// Bottleneck buffer, bytes.
        pub buffer: u64,
        /// Per-packet service time varies by up to this fraction either way.
        pub jitter: f64,
        /// Chance per ACK burst that the medium is taken by someone else for ~`stall`
        /// (0.5x..1.5x): nothing is served or acknowledged meanwhile.
        pub stall_p: f64,
        pub stall: Duration,
        /// Pace at the controller's own rate (BBR) instead of quinn's 1.25 x window / srtt.
        pub decoupled: bool,
    }

    pub struct Outcome {
        pub goodput: f64,
        pub loss: f64,
        pub srtt: Duration,
    }

    struct Rng(u64);
    impl Rng {
        fn f(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    pub fn run(version: Version, p: &Path, seed: u64) -> Outcome {
        let cfg = Arc::new(FerryCcConfig { initial_window: 128 * 1024, version });
        let t0 = Instant::now();
        let mut cc = FerryCc::new(&cfg, t0, 1452);
        let mut rng = Rng(seed.max(1));
        let mtu = 1452u64;
        let mut srtt = Duration::from_millis(20);
        // (sent, Some(time the ACK can leave the receiver) | None = dropped at the bottleneck)
        let mut flight: VecDeque<(Instant, Option<Instant>)> = VecDeque::new();
        let mut in_flight = 0u64;
        let mut link_free = t0;
        // Service completion times of packets accepted into the bottleneck buffer.
        let mut backlog: VecDeque<Instant> = VecDeque::new();
        let mut now = t0;
        let step = Duration::from_micros(50);
        let (warm, end) = (Duration::from_secs(3), Duration::from_secs(10));
        let mut next_burst = t0 + p.burst;
        let (mut tokens, mut last) = (0.0f64, t0);
        let (mut good, mut sent_n, mut lost_n) = (0u64, 0u64, 0u64);
        while now.duration_since(t0) < end {
            let dt = now.duration_since(last).as_secs_f64();
            last = now;
            let w = cc.window();
            let pace = match (p.decoupled, cc.pacing_rate()) {
                (true, Some(r)) => r,
                _ => w as f64 * 1.25 / srtt.as_secs_f64(),
            };
            let cap = ((pace * 0.002) as u64).clamp(2 * mtu, 64 * 1024) as f64;
            tokens = (tokens + pace * dt).min(cap);
            while in_flight + mtu <= w && tokens >= mtu as f64 {
                tokens -= mtu as f64;
                cc.sent(now, mtu);
                in_flight += mtu;
                sent_n += 1;
                while backlog.front().is_some_and(|&d| d <= now) {
                    backlog.pop_front();
                }
                if (backlog.len() as u64 + 1) * mtu > p.buffer {
                    flight.push_back((now, None));
                    continue;
                }
                let svc = mtu as f64 / p.link * (1.0 + p.jitter * (rng.f() * 2.0 - 1.0));
                let done = link_free.max(now) + Duration::from_secs_f64(svc);
                link_free = done;
                backlog.push_back(done);
                flight.push_back((now, Some(done + p.min_rtt)));
            }
            if now >= next_burst {
                let (mut acked_any, mut pending_lost, mut lost_bytes, mut lost_sent) = (false, 0usize, 0u64, now);
                let mut i = 0;
                while i < flight.len() {
                    match flight[i].1 {
                        None => { pending_lost += 1; i += 1; }
                        Some(r) if r <= now => {
                            let sent = flight[i].0;
                            srtt = srtt.mul_f64(0.875) + now.duration_since(sent).mul_f64(0.125);
                            cc.ack(now, sent, mtu, false, srtt);
                            in_flight -= mtu;
                            if now.duration_since(t0) > warm { good += mtu; }
                            acked_any = true;
                            // Everything dropped before this one is now known lost.
                            for k in (i - pending_lost)..i {
                                lost_sent = flight[k].0;
                            }
                            lost_bytes += pending_lost as u64 * mtu;
                            in_flight -= pending_lost as u64 * mtu;
                            lost_n += pending_lost as u64;
                            flight.drain(i - pending_lost..=i);
                            i -= pending_lost;
                            pending_lost = 0;
                        }
                        Some(_) => break,
                    }
                }
                if acked_any {
                    cc.end_acks(now, in_flight, false);
                }
                if lost_bytes > 0 {
                    cc.congestion(now, lost_sent, false, lost_bytes);
                }
                let mut b = p.burst.as_secs_f64() * (0.25 + 1.5 * rng.f());
                if rng.f() < p.stall_p {
                    let st = p.stall.as_secs_f64() * (0.5 + rng.f());
                    b += st;
                    link_free = link_free.max(now) + Duration::from_secs_f64(st);
                }
                next_burst = now + Duration::from_secs_f64(b);
            }
            now += step;
        }
        Outcome { goodput: good as f64 / (end - warm).as_secs_f64(), loss: lost_n as f64 / sent_n.max(1) as f64, srtt }
    }
}

#[cfg(test)]
mod tests {
    use super::sim::{run, Path};
    use super::*;

    fn wifi(burst_ms: u64, buffer_kb: u64) -> Path {
        Path { link: 25e6, min_rtt: Duration::from_millis(4), burst: Duration::from_millis(burst_ms), buffer: buffer_kb << 10, jitter: 0.3,
            stall_p: 0.0, stall: Duration::ZERO, decoupled: false }
    }

    /// v3 as it runs in Ferry: quinn patched to pace at the controller's rate.
    fn v3(p: &mut Path, seed: u64) -> sim::Outcome {
        p.decoupled = true;
        run(Version::V3, p, seed)
    }

    /// The v1 failure: the longer Wi-Fi holds ACKs back, the further v1 falls below the link.
    /// Measured on real Wi-Fi: smoothed RTT ~2x min RTT, v1 at about half of TCP (8 ms row).
    #[test]
    fn v1_starves_on_ack_aggregation() {
        let a = run(Version::V1, &wifi(8, 1024), 7);
        let b = v3(&mut wifi(8, 1024), 7);
        eprintln!("8 ms ACK bursts: v1 {:.1} MB/s, v3 {:.1} MB/s", a.goodput / 1e6, b.goodput / 1e6);
        assert!(a.goodput < 0.7 * 25e6, "v1 should starve here: {}", a.goodput);
        assert!(b.goodput > 0.95 * 25e6);
    }

    /// Steady Wi-Fi, any ACK burst interval, small or large buffer: v3 fills the link with
    /// little loss. (v2 lost 21% with 8 ms bursts into a 256 KB buffer.)
    #[test]
    fn v3_fills_wifi_without_overshoot() {
        for &(burst, buf) in &[(2u64, 256u64), (4, 256), (8, 256), (8, 1024), (16, 2048)] {
            for seed in [3u64, 11] {
                let o = v3(&mut wifi(burst, buf), seed);
                eprintln!("v3 bursts {burst:>2} ms, buffer {buf:>4} KB: {:5.1} MB/s, loss {:4.1}%, srtt {:5.1} ms",
                    o.goodput / 1e6, o.loss * 100.0, o.srtt.as_secs_f64() * 1e3);
                assert!(o.goodput > 0.95 * 25e6, "v3 should fill the link: {burst} ms bursts, {buf} KB: {}", o.goodput);
                assert!(o.loss < 0.015, "v3 loss {:.1}%: {burst} ms bursts, {buf} KB", o.loss * 100.0);
            }
        }
    }

    /// Contended Wi-Fi (5% of ACK bursts followed by a ~40 ms stall): v3 keeps up with v2's
    /// throughput (within 5%) and loses no more (small buffer: 3.6% vs v2's 19.9%; large
    /// buffer: both ~1%).
    #[test]
    fn v3_through_contention() {
        for &(burst, buf) in &[(8u64, 256u64), (16, 2048)] {
            let mut p = wifi(burst, buf);
            p.stall_p = 0.05;
            p.stall = Duration::from_millis(40);
            let a = run(Version::V2, &p, 11);
            let b = v3(&mut p, 11);
            eprintln!("stalls, {burst} ms bursts, {buf} KB: v2 {:.1} MB/s {:.1}%, v3 {:.1} MB/s {:.1}%",
                a.goodput / 1e6, a.loss * 100.0, b.goodput / 1e6, b.loss * 100.0);
            assert!(b.goodput > 0.95 * a.goodput);
            assert!(b.loss <= a.loss + 0.005);
        }
    }

    /// Side by side, for the record (run with --release --nocapture --ignored).
    #[test]
    #[ignore]
    fn compare_versions() {
        for stalls in [false, true] {
            for &(burst, buf) in &[(4u64, 256u64), (8, 256), (8, 1024), (16, 2048)] {
                let mut line = format!("{} bursts {burst:>2} ms, buffer {buf:>4} KB:", if stalls { "stalls" } else { "steady" });
                for (v, dec) in [(Version::V1, false), (Version::V2, false), (Version::V3, false), (Version::V3, true)] {
                    let (mut g, mut l, mut r) = (0.0, 0.0, 0.0);
                    for seed in [3u64, 11, 29] {
                        let mut p = wifi(burst, buf);
                        if stalls {
                            p.stall_p = 0.05;
                            p.stall = Duration::from_millis(40);
                        }
                        p.decoupled = dec;
                        let o = run(v, &p, seed);
                        g += o.goodput / 3.0;
                        l += o.loss / 3.0;
                        r += o.srtt.as_secs_f64() / 3.0;
                    }
                    line += &format!(" {:?}{} {:5.1} MB/s {:4.1}% {:5.1}ms |", v, if dec { "+pace" } else { "" }, g / 1e6, l * 100.0, r * 1e3);
                }
                eprintln!("{line}");
            }
        }
    }
}
