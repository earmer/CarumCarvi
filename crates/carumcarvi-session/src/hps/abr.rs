//! Coherent congestion-aware bitrate controller for Apple High Performance HEVC.
//!
//! # Protocol reality
//! Apple's HPS media protocol (`0x1c` offers + SRTP/SRTCP) supports two adaptation layers:
//! 1. **Native server-side adaptation (preferred, zero disruption):**
//!    Truthful RFC 3550 RTCP Receiver Reports (fraction lost, cumulative lost,
//!    interarrival jitter, LSR/DLSR) plus RFC 4585 NACK feedback let macOS Screen Sharing
//!    adjust encoder quantization and frame pacing continuously with ZERO stream teardown
//!    and ZERO decoder reinitialization.
//! 2. **Bounded offer-cap renegotiation (last resort):**
//!    Changing the hard `kind=0` bitrate ceiling requires a new `0x1c` offer. This controller
//!    uses rapid severity-scaled multiplicative decrease (dropping directly below measured
//!    goodput on constrained links) with strict dwell/cooldown windows so renegotiation
//!    happens rarely, avoids oscillation, and never probes upward on an idle/static desktop.
//!
//! # Distinct bitrate concepts (never conflated)
//! - `requested_bps`: user's selected ceiling (`0` = Adaptive / server-managed).
//! - `negotiated_cap_bps`: cap actually signaled in the active `0x1c` offer (`0` = Auto).
//! - `measured_rx_bps`: actual incoming RTP payload+header throughput over the last window.
//! - `estimated_avail_bps`: smoothed congestion-aware available bandwidth estimate.

use std::time::{Duration, Instant};

/// Ordered bitrate ladder in bits per second. `0` represents server-managed Auto (uncapped).
pub const LADDER_BPS: [u32; 9] = [
    1_000_000,
    2_000_000,
    4_000_000,
    8_000_000,
    12_000_000,
    15_000_000,
    25_000_000,
    40_000_000,
    0,
];

const STATS_WINDOW: Duration = Duration::from_millis(500);
const RENEG_DOWN_DWELL: Duration = Duration::from_secs(3);
const RENEG_UP_DWELL: Duration = Duration::from_secs(18);
const CLEAN_ACTIVE_BEFORE_UP: Duration = Duration::from_secs(12);
const LOSS_CONGESTION_THRESHOLD: f64 = 0.02;
const LOSS_HEAVY_THRESHOLD: f64 = 0.08;
const NACK_RATIO_THRESHOLD: f64 = 0.04;
const JITTER_CONGESTION_MS: f64 = 35.0;
const ACTIVE_MIN_BPS: u32 = 250_000;
const ACTIVE_MIN_FPS: u32 = 3;

/// User bitrate selection. Preserves exact selected value with no duplicate tier remapping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BitratePreset {
    #[default]
    Adaptive,
    Fixed(u32),
}

impl BitratePreset {
    pub const ALL: [Self; 6] = [
        Self::Adaptive,
        Self::Fixed(1_000_000),
        Self::Fixed(2_000_000),
        Self::Fixed(4_000_000),
        Self::Fixed(8_000_000),
        Self::Fixed(12_000_000),
    ];

    pub const EXTENDED: [Self; 8] = [
        Self::Adaptive,
        Self::Fixed(1_000_000),
        Self::Fixed(2_000_000),
        Self::Fixed(4_000_000),
        Self::Fixed(8_000_000),
        Self::Fixed(12_000_000),
        Self::Fixed(25_000_000),
        Self::Fixed(40_000_000),
    ];

    pub fn bps(self) -> u32 {
        match self {
            Self::Adaptive => 0,
            Self::Fixed(bps) => bps,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Adaptive => "Adaptive".to_owned(),
            Self::Fixed(bps) => format_bps(bps),
        }
    }
}

/// Formats an exact bitrate value cleanly without rounding 12 Mbps to 15 Mbps.
pub fn format_bps(bps: u32) -> String {
    if bps == 0 {
        return "Auto".to_owned();
    }
    if bps >= 1_000_000 {
        let mbps = f64::from(bps) / 1_000_000.0;
        if (mbps.round() - mbps).abs() < 0.05 {
            format!("{:.0} Mbps", mbps)
        } else {
            format!("{:.1} Mbps", mbps)
        }
    } else {
        format!("{} kbps", bps / 1000)
    }
}

/// Snapshot of distinct bitrate metrics emitted from the session to telemetry/UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitrateSnapshot {
    /// User-requested ceiling (`0` = Adaptive).
    pub requested_bps: u32,
    /// Hard cap currently signaled in the active `0x1c` offer (`0` = Auto/uncapped).
    pub negotiated_cap_bps: u32,
    /// Actual incoming RTP throughput measured over the last window.
    pub measured_rx_bps: u32,
    /// Congestion-aware estimated available bandwidth.
    pub estimated_avail_bps: u32,
    /// Measured decoded frame rate.
    pub measured_fps: u32,
    /// Measured packet loss fraction (`0..=1000` permille).
    pub loss_permille: u16,
    /// Smoothed RFC 3550 interarrival jitter in milliseconds.
    pub jitter_ms: u16,
}

/// Decision returned by `AdaptiveBitrate::tick`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrAction {
    /// No offer renegotiation needed; rely on continuous RTCP Receiver Reports.
    Hold,
    /// Renegotiate the `0x1c` hard cap to a new target bps.
    RenegotiateCap(u32),
}

pub struct AdaptiveBitrate {
    preset: BitratePreset,
    /// Current hard cap signaled in the active offer (`0` = Auto).
    negotiated_cap_bps: u32,
    /// Smoothed estimate of available network bandwidth.
    estimated_avail_bps: u32,
    /// Measured incoming RTP throughput over the latest completed window.
    measured_rx_bps: u32,
    measured_fps: u32,
    last_loss_fraction: f64,
    last_jitter_ms: f64,
    // Per-window accumulators
    window_start: Instant,
    window_bytes: u64,
    window_packets: u64,
    window_lost: u64,
    window_nacks: u64,
    window_incomplete: u32,
    window_frames: u32,
    window_backlog_peak: usize,
    // State machine timing
    last_reneg: Instant,
    clean_active_dur: Duration,
    congested_streak: u32,
    reneg_count: u32,
    max_observed_active_rx_bps: u32,
    last_step_up_at: Option<Instant>,
    probe_backoff: u32,
}

impl AdaptiveBitrate {
    pub fn new(preset: BitratePreset, now: Instant) -> Self {
        let cap = preset.bps();
        let initial_est = if cap == 0 { 40_000_000 } else { cap };
        Self {
            preset,
            negotiated_cap_bps: cap,
            estimated_avail_bps: initial_est,
            measured_rx_bps: 0,
            measured_fps: 0,
            last_loss_fraction: 0.0,
            last_jitter_ms: 0.0,
            window_start: now,
            window_bytes: 0,
            window_packets: 0,
            window_lost: 0,
            window_nacks: 0,
            window_incomplete: 0,
            window_frames: 0,
            window_backlog_peak: 0,
            last_reneg: now,
            clean_active_dur: Duration::ZERO,
            congested_streak: 0,
            reneg_count: 0,
            max_observed_active_rx_bps: 0,
            last_step_up_at: None,
            probe_backoff: 1,
        }
    }

    /// Updates user bitrate selection. Returns `Some(new_bps)` when the active offer
    /// cap needs to change immediately.
    pub fn set_preset(&mut self, preset: BitratePreset, now: Instant) -> Option<u32> {
        let prev_cap = self.negotiated_cap_bps;
        self.preset = preset;
        let next_cap = preset.bps();
        self.negotiated_cap_bps = next_cap;
        self.estimated_avail_bps = if next_cap == 0 {
            self.estimated_avail_bps.max(4_000_000)
        } else {
            next_cap
        };
        self.last_reneg = now;
        self.clean_active_dur = Duration::ZERO;
        self.congested_streak = 0;
        if next_cap != prev_cap {
            self.reneg_count = self.reneg_count.saturating_add(1);
            Some(next_cap)
        } else {
            None
        }
    }

    pub fn preset(&self) -> BitratePreset {
        self.preset
    }

    pub fn negotiated_cap_bps(&self) -> u32 {
        self.negotiated_cap_bps
    }

    pub fn estimated_avail_bps(&self) -> u32 {
        self.estimated_avail_bps
    }

    pub fn renegotiation_count(&self) -> u32 {
        self.reneg_count
    }

    pub fn snapshot(&self) -> BitrateSnapshot {
        BitrateSnapshot {
            requested_bps: self.preset.bps(),
            negotiated_cap_bps: self.negotiated_cap_bps,
            measured_rx_bps: self.measured_rx_bps,
            estimated_avail_bps: self.estimated_avail_bps,
            measured_fps: self.measured_fps,
            loss_permille: (self.last_loss_fraction.clamp(0.0, 1.0) * 1000.0).round() as u16,
            jitter_ms: self.last_jitter_ms.clamp(0.0, f64::from(u16::MAX)).round() as u16,
        }
    }

    pub fn record_packet(&mut self, bytes: usize) {
        self.window_bytes = self.window_bytes.saturating_add(bytes as u64);
        self.window_packets = self.window_packets.saturating_add(1);
    }

    pub fn record_frame(&mut self) {
        self.window_frames = self.window_frames.saturating_add(1);
    }

    pub fn record_nack(&mut self, missing_packets: usize) {
        self.window_nacks = self.window_nacks.saturating_add(missing_packets as u64);
    }

    pub fn record_loss(&mut self, lost_packets: u64) {
        self.window_lost = self.window_lost.saturating_add(lost_packets.max(1));
    }

    pub fn record_incomplete_frame(&mut self) {
        self.window_incomplete = self.window_incomplete.saturating_add(1);
    }

    pub fn record_jitter_ms(&mut self, jitter_ms: f64) {
        if jitter_ms.is_finite() && jitter_ms >= 0.0 {
            self.last_jitter_ms = jitter_ms;
        }
    }

    pub fn record_backlog(&mut self, pending_units: usize) {
        if pending_units > self.window_backlog_peak {
            self.window_backlog_peak = pending_units;
        }
    }

    /// Evaluates delivery health over the last window.
    /// Returns `AbrAction::RenegotiateCap(bps)` only when an actual cap change is warranted.
    pub fn tick(&mut self, now: Instant) -> AbrAction {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed < STATS_WINDOW {
            return AbrAction::Hold;
        }
        let secs = elapsed.as_secs_f64();
        let rx_bps = ((self.window_bytes as f64 * 8.0) / secs).round() as u32;
        let fps = (f64::from(self.window_frames) / secs).round() as u32;
        let total_expected = self.window_packets.saturating_add(self.window_lost);
        let loss_frac = if total_expected > 0 {
            self.window_lost as f64 / total_expected as f64
        } else {
            0.0
        };
        let nack_ratio = if self.window_packets > 0 {
            self.window_nacks as f64 / self.window_packets as f64
        } else {
            0.0
        };

        self.measured_rx_bps = rx_bps;
        self.measured_fps = fps;
        self.last_loss_fraction = loss_frac;

        let incomplete = self.window_incomplete;
        let backlog = self.window_backlog_peak;

        // Reset window accumulators
        self.window_start = now;
        self.window_bytes = 0;
        self.window_packets = 0;
        self.window_lost = 0;
        self.window_nacks = 0;
        self.window_incomplete = 0;
        self.window_frames = 0;
        self.window_backlog_peak = 0;

        // Determine if the desktop is actually active (not static/idle).
        let is_active = rx_bps >= ACTIVE_MIN_BPS || fps >= ACTIVE_MIN_FPS;
        if is_active && rx_bps > self.max_observed_active_rx_bps {
            self.max_observed_active_rx_bps = rx_bps;
        }

        // Fixed preset: measure only, never renegotiate automatically.
        if self.preset != BitratePreset::Adaptive {
            self.estimated_avail_bps = self.preset.bps();
            return AbrAction::Hold;
        }

        let heavy_congestion = loss_frac >= LOSS_HEAVY_THRESHOLD || incomplete >= 2 || backlog >= 12;
        let mild_congestion = loss_frac >= LOSS_CONGESTION_THRESHOLD
            || nack_ratio >= NACK_RATIO_THRESHOLD
            || incomplete >= 1
            || (is_active && self.last_jitter_ms >= JITTER_CONGESTION_MS);

        if heavy_congestion || mild_congestion {
            self.clean_active_dur = Duration::ZERO;
            self.congested_streak = self.congested_streak.saturating_add(1);
            // If congestion hits shortly after probing up, back off probing to avoid oscillation.
            if self
                .last_step_up_at
                .take()
                .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(6))
            {
                self.probe_backoff = (self.probe_backoff * 2).min(4);
            }

            // Multiplicative decrease anchored to observed goodput so we converge fast
            // even on a 1–2 Mbps link starting from Auto (40+ Mbps).
            let factor = if heavy_congestion {
                0.55
            } else if self.congested_streak >= 2 {
                0.70
            } else {
                0.82
            };
            let base_bps = if rx_bps >= ACTIVE_MIN_BPS {
                rx_bps.min(self.estimated_avail_bps)
            } else {
                self.estimated_avail_bps
            };
            let target_est = ((f64::from(base_bps) * factor).round() as u32)
                .clamp(LADDER_BPS[0], 40_000_000);
            self.estimated_avail_bps = target_est;

            // Choose the highest ladder tier <= target_est.
            let target_cap = floor_tier(target_est);
            let current_eff = if self.negotiated_cap_bps == 0 {
                u32::MAX
            } else {
                self.negotiated_cap_bps
            };
            // Only renegotiate if the cap meaningfully drops AND dwell elapsed.
            // (On first heavy congestion from Auto, allow faster convergence.)
            let dwell = if heavy_congestion && self.negotiated_cap_bps == 0 {
                Duration::from_millis(1500)
            } else {
                RENEG_DOWN_DWELL
            };
            if target_cap < current_eff && now.saturating_duration_since(self.last_reneg) >= dwell {
                self.negotiated_cap_bps = target_cap;
                self.last_reneg = now;
                self.reneg_count = self.reneg_count.saturating_add(1);
                return AbrAction::RenegotiateCap(target_cap);
            }
            return AbrAction::Hold;
        }

        // Clean window!
        self.congested_streak = 0;

        // CRITICAL: Never probe upward on a static/idle desktop.
        // A quiet screen proves zero about available bandwidth.
        if !is_active {
            return AbrAction::Hold;
        }

        self.clean_active_dur = self.clean_active_dur.saturating_add(elapsed);

        // Conservative upward probing: only when actively delivering near our cap
        // with zero loss and low jitter for a sustained period.
        let near_cap = self.negotiated_cap_bps != 0
            && f64::from(rx_bps) >= f64::from(self.negotiated_cap_bps) * 0.55;
        if near_cap && self.last_jitter_ms < JITTER_CONGESTION_MS * 0.7 {
            let next_est = (self.estimated_avail_bps + 500_000).min(40_000_000);
            self.estimated_avail_bps = next_est;

            let needed_clean = CLEAN_ACTIVE_BEFORE_UP * self.probe_backoff;
            let needed_dwell = RENEG_UP_DWELL * self.probe_backoff;
            if self.clean_active_dur >= needed_clean
                && now.saturating_duration_since(self.last_reneg) >= needed_dwell
            {
                let next_cap = next_tier_up(self.negotiated_cap_bps);
                if next_cap != self.negotiated_cap_bps {
                    self.negotiated_cap_bps = next_cap;
                    self.last_reneg = now;
                    self.last_step_up_at = Some(now);
                    self.clean_active_dur = Duration::ZERO;
                    self.reneg_count = self.reneg_count.saturating_add(1);
                    return AbrAction::RenegotiateCap(next_cap);
                }
            }
        } else if self.negotiated_cap_bps == 0 && rx_bps >= ACTIVE_MIN_BPS {
            // Smooth EWMA tracking of available bandwidth while in Auto.
            self.estimated_avail_bps =
                ((f64::from(self.estimated_avail_bps) * 0.85) + (f64::from(rx_bps) * 0.15))
                    .round() as u32;
            self.estimated_avail_bps = self.estimated_avail_bps.max(rx_bps);
        }

        AbrAction::Hold
    }
}

fn floor_tier(bps: u32) -> u32 {
    let mut best = LADDER_BPS[0];
    for &tier in &LADDER_BPS {
        if tier == 0 {
            continue;
        }
        if tier <= bps {
            best = tier;
        }
    }
    best
}

fn next_tier_up(current: u32) -> u32 {
    if current == 0 {
        return 0;
    }
    for (idx, &tier) in LADDER_BPS.iter().enumerate() {
        if tier == current && idx + 1 < LADDER_BPS.len() {
            return LADDER_BPS[idx + 1];
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_exact_bitrate_values_including_12_mbps() {
        assert_eq!(BitratePreset::Adaptive.label(), "Adaptive");
        assert_eq!(BitratePreset::Fixed(1_000_000).label(), "1 Mbps");
        assert_eq!(BitratePreset::Fixed(2_000_000).label(), "2 Mbps");
        assert_eq!(BitratePreset::Fixed(4_000_000).label(), "4 Mbps");
        assert_eq!(BitratePreset::Fixed(8_000_000).label(), "8 Mbps");
        assert_eq!(BitratePreset::Fixed(12_000_000).label(), "12 Mbps");
        assert_eq!(BitratePreset::Fixed(25_000_000).label(), "25 Mbps");
        assert_eq!(BitratePreset::Fixed(40_000_000).label(), "40 Mbps");
    }

    #[test]
    fn idle_static_desktop_never_steps_up_bitrate() {
        let mut t = Instant::now();
        let mut abr = AdaptiveBitrate::new(BitratePreset::Adaptive, t);
        // Simulate starting at 2 Mbps cap after congestion
        abr.negotiated_cap_bps = 2_000_000;
        abr.estimated_avail_bps = 2_000_000;
        // 60 seconds of completely clean idle desktop (very low traffic, 0 fps)
        for _ in 0..120 {
            t += Duration::from_millis(500);
            abr.record_packet(120); // tiny keepalive
            assert_eq!(abr.tick(t), AbrAction::Hold);
        }
        assert_eq!(abr.negotiated_cap_bps(), 2_000_000);
    }

    #[test]
    fn heavy_congestion_converges_fast_to_observed_goodput() {
        let mut t = Instant::now();
        let mut abr = AdaptiveBitrate::new(BitratePreset::Adaptive, t);
        // Suddenly constrained to ~2 Mbps with 15% packet loss
        for _ in 0..4 {
            t += Duration::from_millis(500);
            // ~125 KB in 500 ms = 2 Mbps
            for _ in 0..100 {
                abr.record_packet(1250);
            }
            abr.record_loss(18);
            abr.record_frame();
            abr.record_frame();
            let _ = abr.tick(t);
        }
        assert!(
            abr.negotiated_cap_bps() > 0 && abr.negotiated_cap_bps() <= 2_000_000,
            "expected fast drop to <=2 Mbps, got {}",
            abr.negotiated_cap_bps()
        );
    }
}
