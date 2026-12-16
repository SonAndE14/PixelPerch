//! Shared fast rasterization helpers for effects: easing curves, bilinear
//! sampling, anti-aliased rounded-rect scaling, and buffer reuse.

use crate::layout::RectI;

/// Float rectangle for sub-pixel smooth animations.
#[derive(Clone, Copy, Debug)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectF {
    pub fn from_i(r: RectI) -> RectF {
        RectF { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn lerp(a: RectF, b: RectF, t: f32) -> RectF {
        RectF {
            left: lerp(a.left, b.left, t),
            top: lerp(a.top, b.top, t),
            right: lerp(a.right, b.right, t),
            bottom: lerp(a.bottom, b.bottom, t),
        }
    }

    /// Scales `self` around its center by `scale`, shifted by `(dx, dy)`.
    pub fn scaled(self, scale: f32, dx: f32, dy: f32) -> RectF {
        let cx = (self.left + self.right) * 0.5 + dx;
        let cy = (self.top + self.bottom) * 0.5 + dy;
        let hw = self.width() * 0.5 * scale;
        let hh = self.height() * 0.5 * scale;
        RectF { left: cx - hw, top: cy - hh, right: cx + hw, bottom: cy + hh }
    }

    pub fn to_enclosing_i(self) -> RectI {
        RectI {
            left: self.left.floor() as i32,
            top: self.top.floor() as i32,
            right: self.right.ceil() as i32,
            bottom: self.bottom.ceil() as i32,
        }
    }
}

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

#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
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
    let mut out = Vec::new();
    if w < 64 || h < 64 || px.len() < w * h * 4 {
        return out;
    }
    let mut cur_w = w;
    let mut cur_h = h;
    let mut cur: &[u8] = px;

    for _ in 0..5 {
        let nw = cur_w / 2;
        let nh = cur_h / 2;
        if nw < 24 || nh < 24 {
            break;
        }
        let mut next = vec![0u8; nw * nh * 4];
        let stride = cur_w * 4;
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
        out.push(Mip { w: nw, h: nh, px: next });
        let last = out.last().unwrap();
        cur_w = last.w;
        cur_h = last.h;
        // Borrow safely through slice pointer inside the same loop iteration.
        cur = unsafe { std::slice::from_raw_parts(last.px.as_ptr(), last.px.len()) };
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

/// Blits `px` (`w` x `h`) smoothly scaled into `dst` with subpixel edge
/// anti-aliasing, optional rounded corner clipping (`radius` in px), and
/// `alpha` (`0.0..=1.0`). Writes into `buf` and returns the enclosing `RectI`.
pub fn blit_scaled(
    w: usize,
    h: usize,
    px: &[u8],
    dst: RectF,
    alpha: f32,
    radius: f32,
    buf: &mut Vec<u8>,
) -> RectI {
    if w == 0 || h == 0 || px.len() < w * h * 4 || alpha <= 0.002 {
        buf.clear();
        return RectI::default();
    }
    let dw = dst.width();
    let dh = dst.height();
    if dw < 1.0 || dh < 1.0 {
        buf.clear();
        return RectI::default();
    }
    let rect = dst.to_enclosing_i();
    let fw = rect.width().max(0) as usize;
    let fh = rect.height().max(0) as usize;
    if fw == 0 || fh == 0 {
        buf.clear();
        return RectI::default();
    }

    buf.resize(fw * fh * 4, 0);
    buf.fill(0);

    let r = radius.min(dw * 0.5).min(dh * 0.5).max(0.0);
    let step_x = (w as f32 - 1.0) / dw;
    let step_y = (h as f32 - 1.0) / dh;

    for oy in 0..fh {
        let py = rect.top as f32 + oy as f32 + 0.5;
        let cov_y = ((py - dst.top + 0.5).min(dst.bottom - py + 0.5)).clamp(0.0, 1.0);
        if cov_y <= 0.0 {
            continue;
        }
        let sy = ((py - dst.top) * step_y).clamp(0.0, (h - 1) as f32);
        let row_out = oy * fw * 4;

        // Distance from top/bottom rounded corner band.
        let dy_corner = if r > 0.5 {
            if py < dst.top + r {
                dst.top + r - py
            } else if py > dst.bottom - r {
                py - (dst.bottom - r)
            } else {
                0.0
            }
        } else {
            0.0
        };

        for ox in 0..fw {
            let px_pos = rect.left as f32 + ox as f32 + 0.5;
            let cov_x = ((px_pos - dst.left + 0.5).min(dst.right - px_pos + 0.5)).clamp(0.0, 1.0);
            if cov_x <= 0.0 {
                continue;
            }
            let cov_corner = if dy_corner > 0.0 {
                let dx_corner = if px_pos < dst.left + r {
                    dst.left + r - px_pos
                } else if px_pos > dst.right - r {
                    px_pos - (dst.right - r)
                } else {
                    0.0
                };
                if dx_corner > 0.0 {
                    let dist = (dx_corner * dx_corner + dy_corner * dy_corner).sqrt();
                    (r + 0.5 - dist).clamp(0.0, 1.0)
                } else {
                    1.0
                }
            } else {
                1.0
            };

            let k = alpha * cov_x * cov_y * cov_corner;
            if k <= 0.002 {
                continue;
            }
            let k256 = (k * 256.0).round() as u32;
            let sx = ((px_pos - dst.left) * step_x).clamp(0.0, (w - 1) as f32);
            let s = sample_bilinear(px, w, h, sx, sy);
            let d = row_out + ox * 4;
            for c in 0..4 {
                buf[d + c] = ((s[c] * k256 + 128) >> 8).min(255) as u8;
            }
        }
    }
    rect
}
