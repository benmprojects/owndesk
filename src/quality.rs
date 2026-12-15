//! Picture quality: the three settings a viewer can pick, and how fast a
//! stream may really go on this PC.
//!
//! The viewer sends its choice with the session request (`"quality"`) and can
//! change it during the session (`{"t":"quality","q":…}` on the data channel).
//! A missing or unknown name means Balanced, so older and newer viewers and
//! hosts work with each other.

use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    /// For mobile data: a quarter of Balanced's bits, half its frames.
    Saver,
    /// What every session used before there was a choice.
    #[default]
    Balanced,
    /// Smoother and sharper, for a fast network.
    Best,
}

impl Quality {
    /// The viewer's name for a setting; anything else is `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "saver" => Some(Self::Saver),
            "balanced" => Some(Self::Balanced),
            "best" => Some(Self::Best),
            _ => None,
        }
    }

    /// The viewer's choice, or Balanced when it sent none (an older viewer)
    /// or one this host doesn't know (a newer one).
    pub fn from_request(name: Option<&str>) -> Self {
        name.and_then(Self::from_name).unwrap_or_default()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Saver => "saver",
            Self::Balanced => "balanced",
            Self::Best => "best",
        }
    }

    /// Frames a second to aim for (see `Pace` for what is really used).
    pub fn fps(self) -> u32 {
        match self {
            Self::Saver => 15,
            Self::Balanced => 30,
            Self::Best => 60,
        }
    }

    /// The average bit rate the encoder aims for while the picture is busy
    /// (much less is sent when little changes). Saver's 1.5 Mbit/s is about
    /// 11 MB a minute of scrolling; Best's 15 Mbit/s gives each of 60 frames
    /// a little more than Balanced gives each of its 30.
    pub fn bitrate_bps(self) -> u32 {
        match self {
            Self::Saver => 1_500_000,
            Self::Balanced => 6_000_000,
            Self::Best => 15_000_000,
        }
    }
}

/// Above this, a frame rate needs the graphics card's encoder: OpenH264 on the
/// processor would take cores from the person at the PC, and rarely keeps up.
pub const PROCESSOR_MAX_FPS: u32 = 30;

/// The frame rate an encoder is built for, when `wanted` is asked of it.
pub fn encoder_fps(wanted: u32, hardware: bool) -> u32 {
    if hardware { wanted.max(1) } else { wanted.clamp(1, PROCESSOR_MAX_FPS) }
}

/// The frame rate a stream really runs at. Every frame is converted to the
/// encoder's colour format on the processor, then encoded, so on a big
/// picture or a slower PC 60 frames a second may not fit. Frames sent slower
/// than their timestamps say make the viewer's buffer grow, so when the work
/// for a frame keeps taking most of its time slot, the rate comes down to 30.
pub struct Pace {
    fps: u32,
    /// Frames that took too long, less those that didn't (never below 0).
    slow: u32,
}

impl Pace {
    pub fn new(fps: u32) -> Self {
        Self { fps: fps.max(1), slow: 0 }
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.fps))
    }

    /// Notes how long one frame's work (converting and encoding) took.
    /// Returns true when the frame rate has just come down.
    pub fn record(&mut self, work: Duration) -> bool {
        if self.fps <= PROCESSOR_MAX_FPS {
            return false; // 30 and below have always been fine
        }
        if work * 5 > self.interval() * 4 {
            self.slow += 1;
        } else {
            self.slow = self.slow.saturating_sub(1);
        }
        // About a second more slow frames than quick ones: it doesn't fit.
        if self.slow >= self.fps {
            self.fps = PROCESSOR_MAX_FPS;
            self.slow = 0;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_unknown_means_balanced() {
        for quality in [Quality::Saver, Quality::Balanced, Quality::Best] {
            assert_eq!(Quality::from_name(quality.name()), Some(quality));
        }
        assert_eq!(Quality::from_request(None), Quality::Balanced, "an older viewer");
        assert_eq!(Quality::from_request(Some("ultra")), Quality::Balanced, "a newer viewer");
        assert_eq!(Quality::from_request(Some("saver")), Quality::Saver);
    }

    #[test]
    fn balanced_is_what_sessions_always_used() {
        assert_eq!((Quality::Balanced.fps(), Quality::Balanced.bitrate_bps()), (30, 6_000_000));
        assert!(Quality::Saver.bitrate_bps() < Quality::Balanced.bitrate_bps());
        assert!(Quality::Best.bitrate_bps() > Quality::Balanced.bitrate_bps());
    }

    #[test]
    fn the_processor_encoder_stays_at_30() {
        assert_eq!(encoder_fps(60, false), 30);
        assert_eq!(encoder_fps(15, false), 15);
        assert_eq!(encoder_fps(60, true), 60);
    }

    #[test]
    fn steady_slow_frames_bring_60_down_to_30() {
        let mut pace = Pace::new(60);
        let quick = Duration::from_millis(5);
        let slow = Duration::from_millis(15); // most of a 16.7 ms slot
        for _ in 0..200 {
            assert!(!pace.record(quick));
        }
        // The odd slow frame is not enough.
        for _ in 0..100 {
            assert!(!pace.record(slow));
            assert!(!pace.record(quick));
        }
        assert_eq!(pace.fps(), 60);
        let came_down = (0..60).filter(|_| pace.record(slow)).count();
        assert_eq!((came_down, pace.fps()), (1, 30));
        // And 30 is left alone, however slow.
        assert!(!pace.record(Duration::from_millis(100)));
        assert_eq!(pace.fps(), 30);
    }
}
