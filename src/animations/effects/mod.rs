//! Registered window animations.
//!
//! Adding a new general animation for all window events takes two lines here:
//! 1. Create `src/animations/effects/<name>.rs` implementing `Effect`.
//! 2. Add `mod <name>;` and `&<name>::<Struct>` to `ALL` below.
//!
//! Settings chips, config parsing/validation, and every window listener pick it
//! up automatically without editing any other files.

mod aladdin;
pub mod raster;

use super::registry::Effect;

/// Active effects.

pub static ALL: &[&dyn Effect] = &[&aladdin::Aladdin];
