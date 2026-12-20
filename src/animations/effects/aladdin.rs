//! "Aladdin" (macOS Genie) effect: smooth cubic S-curve funnel warp into or
//! out of the app's dock button.
//!
//! Uses a two-stage macOS Genie curve with mip-filtered trilinear sampling and
//! subpixel edge anti-aliasing so shrinking text and UI lines remain crisp and
//! completely free of shimmer.

use super::raster::{Mip, copy_rest, ease_in_out, ease_out, lerp, sample_mip, smoothstep};
use crate::animations::registry::{Effect, FrameCtx, Kind};
use crate::layout::RectI;

pub struct Aladdin;

impl Effect for Aladdin {
    fn name(&self) -> &'static str {
        "aladdin"
    }

    fn label(&self) -> &'static str {
        "Aladdin"
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::Open, Kind::Close, Kind::Minimize, Kind::Restore]
    }

    fn max_ms(&self, kind: Kind) -> u64 {
        match kind {
            Kind::Open | Kind::Close => 700,
            Kind::Minimize | Kind::Restore => 900,
        }
    }

    fn frame(&self, ctx: &FrameCtx<'_>, q: f32, buf: &mut Vec<u8>) -> RectI {
        warp(ctx.window, ctx.target, ctx.w, ctx.h, ctx.px, ctx.mips, q, buf)
    }
}

pub fn warp(
    src: RectI,
    target: RectI,
    w: usize,
    h: usize,
    px: &[u8],
    mips: &[Mip],
    q: f32,
    buf: &mut Vec<u8>,
) -> RectI {
    if w == 0 || h == 0 || px.len() < w * h * 4 {
        buf.clear();
        return RectI::default();
    }
    let q = q.clamp(0.0, 1.0);
    if q <= 0.001 {
        return copy_rest(src, w, h, px, buf);
    }
    if q >= 0.995 {
        buf.clear();
        return RectI::default();
    }

    let scx = (src.left + src.right) as f32 * 0.5;
    let scy = (src.top + src.bottom) as f32 * 0.5;
    let tcx = (target.left + target.right) as f32 * 0.5;
    let tcy = (target.top + target.bottom) as f32 * 0.5;

    let vertical = (tcy - scy).abs() >= (tcx - scx).abs();
    let forward = if vertical { tcy >= scy } else { tcx >= scx };

    let (sa0, sa1, sn0, sn1) = if vertical {
        (src.top as f32, src.bottom as f32, src.left as f32, src.right as f32)
    } else {
        (src.left as f32, src.right as f32, src.top as f32, src.bottom as f32)
    };
    let (ta_end, ts0, ts1) = if vertical {
        (tcy, target.left as f32, target.right as f32)
    } else {
        (tcx, target.top as f32, target.bottom as f32)
    };
    let (far0, near0) = if forward { (sa0, sa1) } else { (sa1, sa0) };

    // Stage 1 (0..0.34): funnel walls bend smoothly from the window's edges
    // into the dock icon while the near edge rushes into the icon.
    // Stage 2 (0.14..1.0): the far edge pours down through the S-curve funnel.
    let pinch = smoothstep((q / 0.34).clamp(0.0, 1.0));
    let near_t = ease_out((q / 0.56).clamp(0.0, 1.0));
    let far_t = ease_in_out(((q - 0.14) / 0.86).clamp(0.0, 1.0));

    let cur_far = lerp(far0, ta_end, far_t);
    let cur_near = lerp(near0, ta_end, near_t);
    let a_min = cur_far.min(cur_near);
    let a_max = cur_far.max(cur_near);
    if a_max - a_min < 1.0 {
        buf.clear();
        return RectI::default();
    }

    // Anchor the funnel curve along the current visible span from `cur_far`
    // (or `far0` early on) down to `ta_end`, so the top edge stays full width
    // until it actually enters the funnel throat.
    let funnel_start = lerp(far0, cur_far, 0.35);
    let funnel_span = ta_end - funnel_start;
    let span_for = |a: f32| -> (f32, f32) {
        let f = if funnel_span.abs() > 1.0 {
            ((a - funnel_start) / funnel_span).clamp(0.0, 1.0)
        } else {
            1.0
        };
        // Smooth macOS-like S-curve: wide top shoulder, curved waist, narrow neck.
        let s = f * f * (3.0 - 2.0 * f);
        let k = (s * 0.65 + s * s * 0.35) * pinch;
        (lerp(sn0, ts0, k), lerp(sn1, ts1, k))
    };

    let (mut c_min, mut c_max) = (f32::INFINITY, f32::NEG_INFINITY);
    for i in 0..=48 {
        let a = lerp(a_min, a_max, i as f32 / 48.0);
        let (c0, c1) = span_for(a);
        c_min = c_min.min(c0);
        c_max = c_max.max(c1);
    }

    let rect = if vertical {
        RectI {
            left: c_min.floor() as i32,
            top: a_min.floor() as i32,
            right: c_max.ceil() as i32,
            bottom: a_max.ceil() as i32,
        }
    } else {
        RectI {
            left: a_min.floor() as i32,
            top: c_min.floor() as i32,
            right: a_max.ceil() as i32,
            bottom: c_max.ceil() as i32,
        }
    };

    let fw = rect.width().max(0) as usize;
    let fh = rect.height().max(0) as usize;
    if fw == 0 || fh == 0 {
        buf.clear();
        return RectI::default();
    }
    buf.resize(fw * fh * 4, 0);
    buf.fill(0);

    let alpha = if q <= 0.88 { 1.0 } else { (1.0 - (q - 0.88) / 0.12).clamp(0.0, 1.0) };
    let src_across = sn1 - sn0;
    let src_along = sa1 - sa0;
    let sheet_len = (cur_near - cur_far).abs().max(1.0);
    let step_along = src_along / sheet_len;

    let lines = if vertical { fh } else { fw };
    let line_origin = if vertical { rect.top as f32 } else { rect.left as f32 };
    let across_origin = if vertical { rect.left as f32 } else { rect.top as f32 };
    let max_across = if vertical { fw } else { fh };

    for li in 0..lines {
        let a = line_origin + li as f32 + 0.5;
        let cov_a = ((a - a_min + 0.5).min(a_max - a + 0.5)).clamp(0.0, 1.0);
        if cov_a <= 0.0 {
            continue;
        }
        let u_along = ((a - cur_far) / (cur_near - cur_far)).clamp(0.0, 1.0);
        let src_a = if forward { u_along * src_along } else { (1.0 - u_along) * src_along };
        let (c0, c1) = span_for(a);
        let span = c1 - c0;
        if span < 0.8 {
            continue;
        }

        let s0_idx = ((c0.floor() - across_origin) as i32 - 1).max(0) as usize;
        let s1_idx = (((c1.ceil() - across_origin) as i32 + 1).max(0) as usize).min(max_across);
        let step_across = src_across / span;
        let (step_x, step_y) = if vertical { (step_across, step_along) } else { (step_along, step_across) };

        for st in s0_idx..s1_idx {
            let c = across_origin + st as f32 + 0.5;
            let cov_c = ((c - c0 + 0.5).min(c1 - c + 0.5)).clamp(0.0, 1.0);
            if cov_c <= 0.0 {
                continue;
            }
            let k = alpha * cov_a * cov_c;
            if k <= 0.002 {
                continue;
            }
            let k256 = (k * 256.0).round() as u32;
            let src_across_px = ((c - c0) * step_across).clamp(0.0, (src_across - 1.0).max(0.0));
            let (sx, sy) = if vertical { (src_across_px, src_a) } else { (src_a, src_across_px) };
            let sample = sample_mip(w, h, px, mips, sx, sy, step_x, step_y);
            let (ox, oy) = if vertical { (st, li) } else { (li, st) };
            let d = (oy * fw + ox) * 4;
            for ch in 0..4 {
                buf[d + ch] = ((sample[ch] * k256 + 128) >> 8).min(255) as u8;
            }
        }
    }

    rect
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animations::effects::raster::build_mips;

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            v.extend_from_slice(&bgra);
        }
        v
    }

    fn row_span(rect: RectI, px: &[u8], oy: usize) -> (usize, usize) {
        let w = rect.width() as usize;
        let row = &px[oy * w * 4..(oy + 1) * w * 4];
        let lit: Vec<usize> = row.chunks_exact(4).enumerate().filter(|(_, p)| p[3] > 160).map(|(i, _)| i).collect();
        (lit.first().copied().unwrap_or(0), lit.last().copied().unwrap_or(0))
    }

    fn lit_rows(rect: RectI, px: &[u8]) -> Vec<usize> {
        (0..rect.height() as usize).filter(|&oy| row_span(rect, px, oy).1 > row_span(rect, px, oy).0).collect()
    }

    #[test]
    fn aladdin_starts_as_window_and_funnels_into_button() {
        let src = RectI { left: 100, top: 50, right: 300, bottom: 250 };
        let target = RectI { left: 260, top: 500, right: 300, bottom: 520 };
        let px = solid(200, 200, [20, 40, 200, 255]);
        let mips = build_mips(200, 200, &px);
        let mut buf = Vec::new();

        let r0 = warp(src, target, 200, 200, &px, &mips, 0.0, &mut buf);
        assert_eq!(r0, src);

        let r_mid = warp(src, target, 200, 200, &px, &mips, 0.55, &mut buf);
        assert!(r_mid.top > src.top);
        let rows = lit_rows(r_mid, &buf);
        assert!(!rows.is_empty());
        let (t0, t1) = row_span(r_mid, &buf, rows[0]);
        let (b0, b1) = row_span(r_mid, &buf, *rows.last().unwrap());
        assert!(b1 - b0 < t1 - t0, "funnel should narrow toward button: top={} bottom={}", t1 - t0, b1 - b0);

        let r1 = warp(src, target, 200, 200, &px, &mips, 1.0, &mut buf);
        assert_eq!(r1, RectI::default());
        assert!(buf.is_empty());
    }

    #[test]
    fn aladdin_works_for_all_four_dock_edges() {
        let src = RectI { left: 400, top: 300, right: 800, bottom: 600 };
        let px = solid(400, 300, [30, 60, 90, 255]);
        let mips = build_mips(400, 300, &px);
        let mut buf = Vec::new();
        for target in [
            RectI { left: 580, top: 690, right: 620, bottom: 710 },
            RectI { left: 580, top: 190, right: 620, bottom: 210 },
            RectI { left: 190, top: 430, right: 210, bottom: 470 },
            RectI { left: 990, top: 430, right: 1010, bottom: 470 },
        ] {
            let early = warp(src, target, 400, 300, &px, &mips, 0.3, &mut buf);
            let late = warp(src, target, 400, 300, &px, &mips, 0.7, &mut buf);
            let area = |r: RectI| r.width().max(0) * r.height().max(0);
            assert!(area(late) < area(early), "{target:?} did not shrink");
        }
    }
}
