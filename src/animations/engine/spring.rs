//! Damped spring physics and user-selectable animation speed for window
//! animations.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::animations::registry::Kind;

/// Active animation pace (time multiplier: >1.0 slower, <1.0 faster), stored
/// as `f32::to_bits`.
static PACE_BITS: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());

pub fn set_pace(pace: f32) {
    PACE_BITS.store(pace.clamp(0.25, 4.0).to_bits(), Ordering::Release);
}

pub fn pace() -> f32 {
    f32::from_bits(PACE_BITS.load(Ordering::Acquire)).clamp(0.25, 4.0)
}

/// A damped spring for normalized progress `0.0 -> 1.0`.
#[derive(Clone, Copy)]
pub struct Spring {
    value: f32,
    velocity: f32,
    stiffness: f32,
    damping: f32,
}

impl Spring {
    pub fn new(stiffness: f32, damping: f32) -> Spring {
        Spring { value: 0.0, velocity: 0.0, stiffness, damping }
    }

    /// Starts a spring already partway along at `value` (`0.0..=1.0`), used
    /// when reversing an interrupted animation mid-flight on multiclick.
    pub fn from_value(kind: Kind, value: f32) -> Spring {
        let mut s = Spring::for_kind(kind);
        s.value = value.clamp(0.0, 1.0);
        s
    }

    /// Tuned spring preset per window event kind.
    /// At `Normal` (`pace = 1.0`), open/close take ~390 ms and minimize/restore
    /// take ~580 ms so the motion reads smoothly like macOS.
    pub fn for_kind(kind: Kind) -> Spring {
        match kind {
            Kind::Open => Spring::open(),
            Kind::Close => Spring::close(),
            Kind::Minimize | Kind::Restore => Spring::minimize(),
        }
    }

    pub fn open() -> Spring {
        Spring::new(125.0, 20.5)
    }

    pub fn close() -> Spring {
        Spring::new(140.0, 22.0)
    }

    pub fn minimize() -> Spring {
        Spring::new(78.0, 16.8)
    }

    /// Advances the spring by `dt` seconds scaled by the active speed `pace`
    /// (`> 1.0` slower, `< 1.0` faster).
    pub fn step_paced(&mut self, dt: f32, pace: f32) {
        let scaled = (dt / pace.max(0.25)).clamp(0.0, 1.0 / 24.0);
        let steps = 4;
        let sub = scaled / steps as f32;
        for _ in 0..steps {
            let force = (1.0 - self.value) * self.stiffness - self.velocity * self.damping;
            self.velocity += force * sub;
            self.value += self.velocity * sub;
        }
    }

    /// Progress (`0.0` -> `1.0`).
    pub fn value(&self) -> f32 {
        self.value
    }

    /// Whether the spring has settled at `1.0`.
    pub fn done(&self) -> bool {
        (1.0 - self.value).abs() < 0.004 && self.velocity.abs() < 0.025
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn springs_start_promptly_and_settle_cleanly() {
        for kind in [Kind::Open, Kind::Close, Kind::Minimize, Kind::Restore] {
            let mut s = Spring::for_kind(kind);
            assert_eq!(s.value(), 0.0);
            let mut frames = 0;
            while !s.done() && frames < 160 {
                s.step_paced(1.0 / 60.0, 1.0);
                frames += 1;
            }
            assert!(s.done(), "{kind:?} still moving after frames={frames} at {}", s.value());
            assert!((s.value() - 1.0).abs() < 0.02, "{kind:?} ended at {}", s.value());
        }
        let mut slow = Spring::minimize();
        let mut fast = Spring::minimize();
        for _ in 0..10 {
            slow.step_paced(1.0 / 60.0, 2.2);
            fast.step_paced(1.0 / 60.0, 0.45);
        }
        assert!(slow.value() < fast.value());
    }
}
