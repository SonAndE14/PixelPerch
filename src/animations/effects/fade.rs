//! "Fade" effect: soft macOS-inspired dissolve with subtle micro-lift/drop.

use super::raster::{RectF, blit_scaled, copy_rest, ease_in_out};
use crate::animations::registry::{Effect, FrameCtx, Kind};
use crate::layout::RectI;

pub struct Fade;

impl Effect for Fade {
    fn name(&self) -> &'static str {
        "fade"
    }

    fn label(&self) -> &'static str {
        "Fade"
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
        let alpha = 1.0 - e;
        let src = RectF::from_i(ctx.window);

        let (scale, dx, dy) = match ctx.kind {
            Kind::Open | Kind::Close => (1.0 - 0.04 * e, 0.0, 10.0 * e),
            Kind::Minimize | Kind::Restore => {
                let scx = (ctx.window.left + ctx.window.right) as f32 * 0.5;
                let scy = (ctx.window.top + ctx.window.bottom) as f32 * 0.5;
                let tcx = (ctx.target.left + ctx.target.right) as f32 * 0.5;
                let tcy = (ctx.target.top + ctx.target.bottom) as f32 * 0.5;
                let len = ((tcx - scx).powi(2) + (tcy - scy).powi(2)).sqrt().max(1.0);
                let shift = 28.0 * e;
                (1.0 - 0.10 * e, (tcx - scx) / len * shift, (tcy - scy) / len * shift)
            }
        };

        let dst = src.scaled(scale, dx, dy);
        blit_scaled(ctx.w, ctx.h, ctx.px, dst, alpha, ctx.radius * scale, buf)
    }
}
