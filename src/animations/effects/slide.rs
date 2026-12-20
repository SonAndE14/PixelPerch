//! "Slide" effect: smooth glide toward or out of the dock / screen edge.

use super::raster::{RectF, blit_scaled, copy_rest, ease_in_out};
use crate::animations::registry::{Effect, FrameCtx, Kind};
use crate::layout::RectI;

pub struct Slide;

impl Effect for Slide {
    fn name(&self) -> &'static str {
        "slide"
    }

    fn label(&self) -> &'static str {
        "Slide"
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

        let e = ease_in_out(q);
        let src = RectF::from_i(ctx.window);
        let scx = (ctx.window.left + ctx.window.right) as f32 * 0.5;
        let scy = (ctx.window.top + ctx.window.bottom) as f32 * 0.5;
        let tcx = (ctx.target.left + ctx.target.right) as f32 * 0.5;
        let tcy = (ctx.target.top + ctx.target.bottom) as f32 * 0.5;

        let travel = match ctx.kind {
            Kind::Open | Kind::Close => 0.22 * e,
            Kind::Minimize | Kind::Restore => 0.55 * e,
        };
        let scale = match ctx.kind {
            Kind::Open | Kind::Close => 1.0 - 0.10 * e,
            Kind::Minimize | Kind::Restore => 1.0 - 0.35 * e,
        };
        let alpha = (1.0 - e).powf(0.85);
        let dst = src.scaled(scale, (tcx - scx) * travel, (tcy - scy) * travel);
        blit_scaled(ctx.w, ctx.h, ctx.px, dst, alpha, ctx.radius * scale, buf)
    }
}
