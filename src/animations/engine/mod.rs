//! Pluggable window animation player.
//!
//! - `capture`  - GDI BitBlt snapshot and window lookup
//! - `overlay`  - click-through layered popup for frames
//! - `spring`   - critically damped spring, the easing curve
//! - `spots`    - dock/taskbar button lookup (minimize target)
//! - `player`   - render thread: queue, hide, render, unhide
//! - `hooks`    - WH_KEYBOARD_LL + WH_MOUSE_LL (Alt+F4, dock click)

pub mod capture;
pub mod hooks;
pub mod overlay;
pub mod player;
pub mod spots;
pub mod spring;
