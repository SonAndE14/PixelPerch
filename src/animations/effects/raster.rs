//! Shared fast rasterization helpers for effects: easing curves, bilinear
//! sampling, and buffer reuse.

use crate::layout::RectI;

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

#[inline]
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t)
}

/// Copies the original snapshot directly into `buf` when at rest (`q <= 0`).
pub fn copy_rest(window: RectI, w: usize, h: usize, px: &[u8], buf: &mut Vec<u8>) -> RectI {
    let need = w * h * 4;
    if px.len() < need {
        buf.clear();
        return RectI::default();
    }
    buf.resize(need, 0);
    buf.copy_from_slice(&px[..need]);
    window
}

/// One 2x downsampled mipmap level (premultiplied BGRA).
pub struct Mip {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

/// Builds a 2x box-filtered mip pyramid down to ~48 px so shrinking windows
/// (especially the narrow funnel neck of Aladdin) stay smooth without shimmer.
pub fn build_mips(w: usize, h: usize, px: &[u8]) -> Vec<Mip> {
    let mut out: Vec<Mip> = Vec::new();
    if w < 64 || h < 64 || px.len() < w * h * 4 {
        return out;
    }
    let mut cur_w = w;
    let mut cur_h = h;
    let mut cur_owned: Option<Vec<u8>> = None;

    for _ in 0..5 {
        let nw = cur_w / 2;
        let nh = cur_h / 2;
        if nw < 24 || nh < 24 {
            break;
        }
        let mut next = vec![0u8; nw * nh * 4];
        let stride = cur_w * 4;
        let cur: &[u8] = cur_owned.as_deref().unwrap_or(px);
        for y in 0..nh {
            let r0 = (y * 2) * stride;
            let r1 = (y * 2 + 1) * stride;
            let dst_row = y * nw * 4;
            for x in 0..nw {
                let x0 = x * 8;
                let d = dst_row + x * 4;
                for c in 0..4 {
                    let sum = cur[r0 + x0 + c] as u32
                        + cur[r0 + x0 + 4 + c] as u32
                        + cur[r1 + x0 + c] as u32
                        + cur[r1 + x0 + 4 + c] as u32;
                    next[d + c] = ((sum + 2) >> 2) as u8;
                }
            }
        }
        cur_w = nw;
        cur_h = nh;
        cur_owned = Some(next.clone());
        out.push(Mip { w: nw, h: nh, px: next });
    }
    out
}

/// Picks the best mipmap level for `scale_down >= 1.0` and samples bilinearly
/// (with level blending when between mip levels for buttery smooth shrinking).
#[inline]
pub fn sample_mip(
    w: usize,
    h: usize,
    px: &[u8],
    mips: &[Mip],
    sx: f32,
    sy: f32,
    step_x: f32,
    step_y: f32,
) -> [u32; 4] {
    let step = step_x.max(step_y);
    if step <= 1.35 || mips.is_empty() {
        return sample_bilinear(px, w, h, sx, sy);
    }
    let lod = step.log2().clamp(0.0, mips.len() as f32);
    let idx = (lod.floor() as usize).min(mips.len());
    let frac = lod - idx as f32;

    let (w0, h0, p0, div0) = if idx == 0 {
        (w, h, px, 1.0_f32)
    } else {
        let m = &mips[idx - 1];
        (m.w, m.h, m.px.as_slice(), (1usize << idx) as f32)
    };
    let s0 = sample_bilinear(p0, w0, h0, sx / div0, sy / div0);

    if frac < 0.05 || idx >= mips.len() {
        return s0;
    }
    let m1 = &mips[idx];
    let div1 = (1usize << (idx + 1)) as f32;
    let s1 = sample_bilinear(&m1.px, m1.w, m1.h, sx / div1, sy / div1);
    let f256 = (frac * 256.0).round() as u32;
    let inv = 256 - f256;
    [
        (s0[0] * inv + s1[0] * f256 + 128) >> 8,
        (s0[1] * inv + s1[1] * f256 + 128) >> 8,
        (s0[2] * inv + s1[2] * f256 + 128) >> 8,
        (s0[3] * inv + s1[3] * f256 + 128) >> 8,
    ]
}

/// Bilinear sample of premultiplied BGRA from `px` (`w` x `h`) at float pixel
/// `(sx, sy)` using 8-bit fractional weights (`0..=256`).
#[inline]
pub fn sample_bilinear(px: &[u8], w: usize, h: usize, sx: f32, sy: f32) -> [u32; 4] {
    let fx = sx.clamp(0.0, (w - 1) as f32);
    let fy = sy.clamp(0.0, (h - 1) as f32);
    let x0 = fx as usize;
    let y0 = fy as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let wx = ((fx - x0 as f32) * 256.0) as u32;
    let wy = ((fy - y0 as f32) * 256.0) as u32;
    let iwx = 256 - wx;
    let iwy = 256 - wy;

    let o00 = (y0 * w + x0) * 4;
    let o10 = (y0 * w + x1) * 4;
    let o01 = (y1 * w + x0) * 4;
    let o11 = (y1 * w + x1) * 4;

    let w00 = iwx * iwy;
    let w10 = wx * iwy;
    let w01 = iwx * wy;
    let w11 = wx * wy;

    let mut out = [0u32; 4];
    for c in 0..4 {
        let v = px[o00 + c] as u32 * w00
            + px[o10 + c] as u32 * w10
            + px[o01 + c] as u32 * w01
            + px[o11 + c] as u32 * w11;
        out[c] = (v + 32768) >> 16;
    }
    out
}
