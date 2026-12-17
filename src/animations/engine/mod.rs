//! Pluggable window animation player.
//!
//! - `capture`  - GDI BitBlt snapshot and window lookup
//! - `overlay`  - click-through layered popup for frames
//! - `spring`   - critically damped spring, the easing curve
//! - `spots`    - dock/taskbar button lookup (minimize target)

pub mod capture;
pub mod overlay;
pub mod spots;
pub mod spring;
