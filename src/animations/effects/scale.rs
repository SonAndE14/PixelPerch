//! "Scale" effect: macOS-style Scale & Zoom.
//!
//! - `Open` / `Close`: crisp centered zoom (0.85 <-> 1.0) + smooth alpha.
//! - `Minimize` / `Restore`: macOS "Scale effect" gliding smoothly between the
//!   window's rectangle and its dock icon.

use super::raster::{RectF, blit_scaled, copy_rest, ease_in_out, ease_out_cubic};
use crate::animations::registry::{Effect, FrameCtx, Kind};
use crate::layout::RectI;

pub struct Scale;

impl Effect for Scale {
    fn name(&self) -> &'static str {
        "scale"
    }

    fn label(&self) -> &'static str {
        "Scale"
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::Open, Kind::Close, Kind::Minimize, Kind::Restore]
    }

    fn frame(&self, ctx: &FrameCtx<'_>, q: f32, buf: &mut Vec<u8>) -> RectI {
        let q = q.clamp(0.0, 1.0);
        if q <= 0.001 {
            return copy_rest(ctx.window, ctx.w, ctx.h, ctx.px, buf);
        }
        if q >= 0.995 {
            buf.clear();
            return RectI::default();
        }

        let src = RectF::from_i(ctx.window);
        match ctx.kind {
            Kind::Open | Kind::Close => {
                let e = ease_out_cubic(q);
                let scale = 1.0 - 0.16 * e;
                let alpha = (1.0 - q).powf(1.25);
                let dst = src.scaled(scale, 0.0, 8.0 * e);
                blit_scaled(ctx.w, ctx.h, ctx.px, dst, alpha, ctx.radius * scale, buf)
            }
            Kind::Minimize | Kind::Restore => {
                let e = ease_in_out(q);
                let tgt = RectF::from_i(ctx.target);
                let dst = RectF::lerp(src, tgt, e);
                let alpha = if q <= 0.72 { 1.0 } else { (1.0 - (q - 0.72) / 0.28).clamp(0.0, 1.0) };
                let r = ctx.radius * (1.0 - 0.5 * e);
                blit_scaled(ctx.w, ctx.h, ctx.px, dst, alpha, r, buf)
            }
        }
    }
}
