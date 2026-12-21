//! The catalogue of window animations.
//!
//! Each window lifecycle event (`Kind`) is independent:
//! - `"windows-open"` -> `Kind::Open`
//! - `"windows-close"` -> `Kind::Close`
//! - `"windows-minimize"` -> `Kind::Minimize`
//! - `"windows-restore"` -> `Kind::Restore`
//!
//! Listeners look up the configured effect here (for example
//! `"windows-close-aladdin"`). Adding a new general animation only requires
//! creating a module under `effects/` implementing `Effect` and adding one
//! entry in `effects::ALL`.

use super::effects;
use super::engine::spring::Spring;
use crate::config::AnimationsCfg;
use crate::layout::RectI;

/// Config value meaning "use Windows' own animation (do nothing)".
pub const WINDOWS: &str = "windows";
/// Config value for `restore` meaning "mirror the minimize animation".
pub const FOLLOW: &str = "follow";

/// What a window is doing when an effect plays.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Kind {
    Open,
    Close,
    Minimize,
    Restore,
}

impl Kind {
    /// Its id: the first part of an effect's full name (`"windows-close"`).
    pub fn id(self) -> &'static str {
        match self {
            Kind::Open => "windows-open",
            Kind::Close => "windows-close",
            Kind::Minimize => "windows-minimize",
            Kind::Restore => "windows-restore",
        }
    }

    /// True when the window is appearing (`Open` or `Restore`).
    pub fn is_entrance(self) -> bool {
        matches!(self, Kind::Open | Kind::Restore)
    }
}

/// Everything an effect needs to draw one frame.
pub struct FrameCtx<'a> {
    pub kind: Kind,
    /// The window's resting screen rectangle (physical px).
    pub window: RectI,
    /// The dock / taskbar icon rectangle (or screen fallback).
    pub target: RectI,
    /// Snapshot dimensions and premultiplied BGRA pixels (`w * h * 4`).
    pub w: usize,
    pub h: usize,
    pub px: &'a [u8],
    /// Prefiltered 2x mip levels built once per animation for anti-aliased downscaling.
    pub mips: &'a [super::effects::raster::Mip],
    /// Window corner radius hint in physical px (0 for square/maximized).
    pub radius: f32,
}

/// One general window animation.
///
/// `q` always runs from `0.0` (the window resting at full size) to `1.0`
/// (vanished / folded into `target`). Exits (`Close`, `Minimize`) play
/// `0.0 -> 1.0`; entrances (`Open`, `Restore`) play `1.0 -> 0.0`.
pub trait Effect: Sync {
    /// Config id suffix, e.g. `"aladdin"` in `"windows-close-aladdin"`.
    fn name(&self) -> &'static str;

    /// Display label shown in Settings.
    fn label(&self) -> &'static str;

    /// Which window events this effect supports.
    fn kinds(&self) -> &'static [Kind];

    /// The spring physics for `kind`.
    fn spring(&self, kind: Kind) -> Spring {
        Spring::for_kind(kind)
    }

    /// Hard cap on animation duration in ms.
    fn max_ms(&self, kind: Kind) -> u64 {
        match kind {
            Kind::Open | Kind::Close => 480,
            Kind::Minimize | Kind::Restore => 620,
        }
    }

    /// Renders one frame at progress `q` (`0.0` = full window, `1.0` = gone)
    /// into `buf` (premultiplied BGRA) and returns the screen rectangle to
    /// place it at. Returning an empty rect ends the frame early.
    fn frame(&self, ctx: &FrameCtx<'_>, q: f32, buf: &mut Vec<u8>) -> RectI;
}

/// The effect named `name` for `kind`, if registered and supporting `kind`.
pub fn find(kind: Kind, name: &str) -> Option<&'static dyn Effect> {
    effects::ALL
        .iter()
        .copied()
        .find(|e| e.kinds().contains(&kind) && e.name().eq_ignore_ascii_case(name))
}

/// All effects supporting `kind`, in registration order.
pub fn available(kind: Kind) -> impl Iterator<Item = &'static dyn Effect> {
    effects::ALL.iter().copied().filter(move |e| e.kinds().contains(&kind))
}

/// Resolves which effect (if any) is configured for `kind`.
/// Returns `None` when `"windows"` is chosen (or unknown).
pub fn resolve(kind: Kind, cfg: &AnimationsCfg) -> Option<&'static dyn Effect> {
    let name = match kind {
        Kind::Open => cfg.effective_open(),
        Kind::Close => cfg.effective_close(),
        Kind::Minimize => cfg.effective_minimize(),
        Kind::Restore => {
            let r = cfg.restore.as_str();
            if r.eq_ignore_ascii_case(FOLLOW) {
                cfg.effective_minimize()
            } else {
                r
            }
        }
    };
    if name.eq_ignore_ascii_case(WINDOWS) || name.is_empty() {
        return None;
    }
    find(kind, name)
}

/// Whether `value` is a valid config value for `kind`.
pub fn is_valid_setting(kind: Kind, value: &str) -> bool {
    value.eq_ignore_ascii_case(WINDOWS)
        || (kind == Kind::Restore && value.eq_ignore_ascii_case(FOLLOW))
        || find(kind, value).is_some()
}

/// Canonical lowercase config value for `kind`, or `"windows"` if invalid.
pub fn normalize_setting(kind: Kind, value: &str) -> &'static str {
    if value.eq_ignore_ascii_case(WINDOWS) {
        return WINDOWS;
    }
    if kind == Kind::Restore && value.eq_ignore_ascii_case(FOLLOW) {
        return FOLLOW;
    }
    find(kind, value).map_or(WINDOWS, |e| e.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_are_found_by_kind_and_name() {
        for kind in [Kind::Open, Kind::Close, Kind::Minimize, Kind::Restore] {
            assert!(find(kind, "aladdin").is_some());
        }
        assert!(find(Kind::Close, "Aladdin").is_some());
        assert!(find(Kind::Close, "nope").is_none());
        assert!(!available(Kind::Close).collect::<Vec<_>>().is_empty());
    }

    #[test]
    fn kind_ids_and_directions_are_consistent() {
        assert_eq!(Kind::Open.id(), "windows-open");
        assert_eq!(Kind::Close.id(), "windows-close");
        assert_eq!(Kind::Minimize.id(), "windows-minimize");
        assert_eq!(Kind::Restore.id(), "windows-restore");
        assert!(Kind::Open.is_entrance());
        assert!(Kind::Restore.is_entrance());
        assert!(!Kind::Close.is_entrance());
        assert!(!Kind::Minimize.is_entrance());
    }

    #[test]
    fn restore_follows_minimize_when_set_to_follow() {
        let mut cfg = AnimationsCfg::default();
        assert!(resolve(Kind::Restore, &cfg).is_none());
        cfg.minimize = "aladdin".into();
        assert_eq!(resolve(Kind::Restore, &cfg).map(|e| e.name()), Some("aladdin"));
        cfg.restore = "windows".into();
        assert!(resolve(Kind::Restore, &cfg).is_none());
        cfg.restore = "aladdin".into();
        assert_eq!(resolve(Kind::Restore, &cfg).map(|e| e.name()), Some("aladdin"));
    }

    #[test]
    fn frames_start_at_window_and_finish_without_panicking() {
        let window = RectI { left: 100, top: 80, right: 340, bottom: 260 };
        let button = RectI { left: 500, top: 1030, right: 536, bottom: 1066 };
        let px = vec![200u8; 240 * 180 * 4];
        let mips = super::effects::raster::build_mips(240, 180, &px);
        let mut buf = Vec::new();
        for effect in effects::ALL {
            for &kind in effect.kinds() {
                let ctx = FrameCtx { kind, window, target: button, w: 240, h: 180, px: &px, mips: &mips, radius: 8.0 };
                let r0 = effect.frame(&ctx, 0.0, &mut buf);
                assert_eq!(r0, window, "{} {:?} at q=0", effect.name(), kind);
                let r_mid = effect.frame(&ctx, 0.5, &mut buf);
                assert!(r_mid.width() > 0 && r_mid.height() > 0, "{} {:?} at q=0.5", effect.name(), kind);
                let _r1 = effect.frame(&ctx, 1.0, &mut buf);
            }
        }
    }
}
