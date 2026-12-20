//! Animations for app windows: independent event listeners (`listen/`),
//! a plug-and-play catalogue of effects (`effects/`), and shared playback
//! plumbing (`engine/`).

pub mod effects;
pub mod engine;
pub mod listen;
pub mod registry;
pub mod state;

pub use engine::spots;

use crate::config::AnimationsCfg;
use engine::hooks::HookHost;
use registry::Kind;

/// Owns the active animation hooks/player while any window event animation
/// is configured; idle (zero threads, zero hooks) when all are `"windows"`.
#[derive(Default)]
pub struct Manager {
    host: Option<HookHost>,
}

impl Manager {
    pub fn sync(&mut self, cfg: &AnimationsCfg) -> Result<(), String> {
        let open = registry::resolve(Kind::Open, cfg);
        let close = registry::resolve(Kind::Close, cfg);
        let minimize = registry::resolve(Kind::Minimize, cfg);
        let restore = registry::resolve(Kind::Restore, cfg);

        listen::windows_open::configure(open);
        listen::windows_close::configure(close);
        listen::windows_minimize::configure(minimize);
        listen::windows_restore::configure(restore);
        engine::spring::set_pace(cfg.speed.pace());

        let any_on = open.is_some() || close.is_some() || minimize.is_some() || restore.is_some();
        if any_on {
            engine::spots::warm_up();
            if self.host.is_none() {
                let host = HookHost::start()?;
                listen::set_player(host.player());
                self.host = Some(host);
            }
        } else {
            listen::set_player(None);
            self.host = None;
        }
        Ok(())
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        listen::windows_open::configure(None);
        listen::windows_close::configure(None);
        listen::windows_minimize::configure(None);
        listen::windows_restore::configure(None);
        listen::set_player(None);
        state::flush_sync();
    }
}

/// Called by the dock right before posting `WM_CLOSE` to `hwnd`.
pub fn on_close(hwnd: isize) {
    listen::windows_close::on_command(hwnd);
}

/// Called by the dock right before `ShowWindow(SW_MINIMIZE)` on `hwnd`.
pub fn on_minimize(hwnd: isize) {
    listen::windows_minimize::on_command(hwnd);
}

/// Called by the dock right before `ShowWindow(SW_RESTORE)` on `hwnd`.
pub fn on_restore(hwnd: isize) {
    listen::windows_restore::on_command(hwnd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_harmless_when_inactive() {
        on_close(0);
        on_minimize(0);
        on_restore(0);
    }
}
