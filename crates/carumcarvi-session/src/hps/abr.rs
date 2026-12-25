//! Deterministic AIMD adaptive bitrate controller for Apple High Performance HEVC.
//!
//! Uses a discrete bitrate ladder (2 Mbps up to 40 Mbps, plus `0` for server-managed Auto).
//! - Steps down immediately on packet loss, heavy NACK bursts, or decode stalls.
//! - Steps up gradually after sustained clean delivery.
//! - Respects a user-configured ceiling (or `0` for full adaptive range).

use std::time::{Duration, Instant};

/// Discrete bitrate ladder in bits per second. `0` represents server-managed Auto (uncapped).
pub const LADDER_BPS: [u32; 7] = [
    2_000_000,
    4_000_000,
    8_000_000,
    15_000_000,
    25_000_000,
    40_000_000,
    0,
];

const STEP_DOWN_COOLDOWN: Duration = Duration::from_secs(4);
const STEP_UP_INTERVAL: Duration = Duration::from_secs(12);
const NACK_CONGESTION_THRESHOLD: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrMode {
    Adaptive,
    Fixed(u32),
}

pub struct AdaptiveBitrate {
    mode: AbrMode,
    tier: usize,
    last_change: Instant,
    clean_since: Instant,
    window_losses: u32,
    window_nacks: u32,
    window_bytes: u64,
    window_frames: u32,
    window_start: Instant,
    measured_kbps: u32,
    measured_fps: u32,
}

impl AdaptiveBitrate {
    pub fn new(initial_mode: AbrMode, now: Instant) -> Self {
        let tier = match initial_mode {
            AbrMode::Adaptive => LADDER_BPS.len() - 1, // Start at server-managed Auto
            AbrMode::Fixed(bps) => nearest_tier(bps),
        };
        Self {
            mode: initial_mode,
            tier,
            last_change: now,
            clean_since: now,
            window_losses: 0,
            window_nacks: 0,
            window_bytes: 0,
            window_frames: 0,
            window_start: now,
            measured_kbps: 0,
            measured_fps: 0,
        }
    }

    pub fn set_mode(&mut self, mode: AbrMode, now: Instant) -> Option<u32> {
        let prev = self.current_bps();
        self.mode = mode;
        self.tier = match mode {
            AbrMode::Adaptive => LADDER_BPS.len() - 1,
            AbrMode::Fixed(bps) => nearest_tier(bps),
        };
        self.last_change = now;
        self.clean_since = now;
        self.window_losses = 0;
        self.window_nacks = 0;
        let next = self.current_bps();
        (next != prev).then_some(next)
    }

    pub fn current_bps(&self) -> u32 {
        match self.mode {
            AbrMode::Adaptive => LADDER_BPS[self.tier],
            AbrMode::Fixed(bps) => bps,
        }
    }

    pub fn tier_label(&self) -> &'static str {
        match self.current_bps() {
            0 => "Auto",
            bps if bps <= 2_500_000 => "2 Mbps",
            bps if bps <= 5_000_000 => "4 Mbps",
            bps if bps <= 10_000_000 => "8 Mbps",
            bps if bps <= 18_000_000 => "15 Mbps",
            bps if bps <= 30_000_000 => "25 Mbps",
            _ => "40 Mbps",
        }
    }

    pub fn measured_kbps(&self) -> u32 {
        self.measured_kbps
    }

    pub fn measured_fps(&self) -> u32 {
        self.measured_fps
    }

    pub fn record_packet(&mut self, bytes: usize) {
        self.window_bytes = self.window_bytes.saturating_add(bytes as u64);
    }

    pub fn record_frame(&mut self) {
        self.window_frames = self.window_frames.saturating_add(1);
    }

    pub fn record_nack(&mut self, count: usize) {
        self.window_nacks = self.window_nacks.saturating_add(count as u32);
    }

    pub fn record_loss(&mut self) {
        self.window_losses = self.window_losses.saturating_add(1);
    }

    /// Evaluates current network health and returns `Some(new_bps)` when the stream
    /// should renegotiate to a lower or higher bitrate tier.
    pub fn tick(&mut self, now: Instant) -> Option<u32> {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64();
            self.measured_kbps = ((self.window_bytes as f64 * 8.0) / 1000.0 / secs) as u32;
            self.measured_fps = (f64::from(self.window_frames) / secs).round() as u32;
            self.window_bytes = 0;
            self.window_frames = 0;
            self.window_start = now;
        }

        if self.mode != AbrMode::Adaptive {
            self.window_losses = 0;
            self.window_nacks = 0;
            return None;
        }

        let congested = self.window_losses > 0 || self.window_nacks >= NACK_CONGESTION_THRESHOLD;
        if congested {
            self.clean_since = now;
            if self.tier > 0 && now.saturating_duration_since(self.last_change) >= STEP_DOWN_COOLDOWN
            {
                // Drop down more aggressively if we hit repeated loss.
                let drop_by = if self.window_losses >= 2 { 2 } else { 1 };
                self.tier = self.tier.saturating_sub(drop_by);
                self.last_change = now;
                self.window_losses = 0;
                self.window_nacks = 0;
                return Some(LADDER_BPS[self.tier]);
            }
            self.window_losses = 0;
            self.window_nacks = 0;
            return None;
        }

        if self.tier + 1 < LADDER_BPS.len()
            && now.saturating_duration_since(self.clean_since) >= STEP_UP_INTERVAL
            && now.saturating_duration_since(self.last_change) >= STEP_UP_INTERVAL
        {
            self.tier += 1;
            self.last_change = now;
            self.clean_since = now;
            return Some(LADDER_BPS[self.tier]);
        }

        None
    }
}

fn nearest_tier(bps: u32) -> usize {
    if bps == 0 {
        return LADDER_BPS.len() - 1;
    }
    LADDER_BPS
        .iter()
        .enumerate()
        .take(LADDER_BPS.len() - 1)
        .min_by_key(|(_, tier)| tier.abs_diff(bps))
        .map(|(idx, _)| idx)
        .unwrap_or(LADDER_BPS.len() - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_down_on_loss_and_recovers_after_clean_window() {
        let start = Instant::now();
        let mut abr = AdaptiveBitrate::new(AbrMode::Adaptive, start);
        assert_eq!(abr.current_bps(), 0); // Auto

        // Loss after cooldown drops tier 6 -> 5 (40 Mbps)
        abr.record_loss();
        let t1 = start + Duration::from_secs(5);
        assert_eq!(abr.tick(t1), Some(40_000_000));

        // Heavy loss drops 2 tiers 5 -> 3 (15 Mbps)
        abr.record_loss();
        abr.record_loss();
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(abr.tick(t2), Some(15_000_000));

        // Sustained clean delivery steps up 3 -> 4 (25 Mbps)
        let t3 = t2 + Duration::from_secs(13);
        assert_eq!(abr.tick(t3), Some(25_000_000));
    }

    #[test]
    fn fixed_mode_does_not_auto_change() {
        let start = Instant::now();
        let mut abr = AdaptiveBitrate::new(AbrMode::Fixed(8_000_000), start);
        abr.record_loss();
        abr.record_nack(50);
        assert_eq!(abr.tick(start + Duration::from_secs(10)), None);
        assert_eq!(abr.current_bps(), 8_000_000);
    }
}
