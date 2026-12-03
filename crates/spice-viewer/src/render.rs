//! Scaling the visible part of the guest framebuffer into the window buffer.

use spice_session::{CursorShape, Pixmap};

const BACKGROUND: u32 = 0x0020_2020;

/// Scales up to this factor above a whole number are reduced to it: a thin
/// border is better than resampling every pixel.
const SNAP: f64 = 1.02;

/// The part of the guest surface that is shown: the guest monitor. Surfaces
/// are often larger than the monitor, and the excess must not be displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    pub fn whole(width: u32, height: u32) -> Self {
        Self { x: 0, y: 0, width, height }
    }

    /// Restricts the area to a `width` x `height` surface.
    pub fn clamped(self, width: u32, height: u32) -> Self {
        let x = self.x.min(width);
        let y = self.y.min(height);
        Self { x, y, width: self.width.min(width - x), height: self.height.min(height - y) }
    }
}

/// Where the area lands inside the window (letterboxed, aspect kept).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Guest pixels -> window pixels.
    pub scale: f64,
}

impl Viewport {
    pub fn fit(area_w: u32, area_h: u32, win_w: u32, win_h: u32) -> Self {
        if area_w == 0 || area_h == 0 {
            return Self { x: 0, y: 0, width: 0, height: 0, scale: 1.0 };
        }
        let scale = (f64::from(win_w) / f64::from(area_w)).min(f64::from(win_h) / f64::from(area_h));
        let whole = scale.floor();
        let scale = if whole >= 1.0 && scale / whole <= SNAP { whole } else { scale };
        let width = ((f64::from(area_w) * scale).round() as u32).min(win_w);
        let height = ((f64::from(area_h) * scale).round() as u32).min(win_h);
        Self { x: (win_w - width) / 2, y: (win_h - height) / 2, width, height, scale }
    }

    /// Window position -> guest surface position (clamped to the area).
    pub fn to_guest(self, x: f64, y: f64, area: Area) -> (u32, u32) {
        let gx = ((x - f64::from(self.x)) / self.scale).floor();
        let gy = ((y - f64::from(self.y)) / self.scale).floor();
        let gx = gx.clamp(0.0, f64::from(area.width.saturating_sub(1))) as u32;
        let gy = gy.clamp(0.0, f64::from(area.height.saturating_sub(1))) as u32;
        (area.x + gx, area.y + gy)
    }
}

/// The source pixels covered by each destination pixel along one axis.
struct Coverage {
    /// `(source index, weight)`; the weights of one destination pixel sum to 256.
    taps: Vec<(usize, u32)>,
    /// End of each destination pixel's run in `taps`.
    ends: Vec<usize>,
}

impl Coverage {
    /// Maps `src` pixels starting at `offset` onto `dst` pixels.
    fn new(offset: usize, src: usize, dst: usize) -> Self {
        let mut taps = Vec::with_capacity(src + dst);
        let mut ends = Vec::with_capacity(dst);
        // In units of 1/dst source pixels, destination pixel `d` covers `d*src..(d+1)*src`.
        for d in 0..dst {
            let (lo, hi) = (d * src, (d + 1) * src);
            let mut done = 0;
            for s in lo / dst..hi.div_ceil(dst) {
                // Rounding the running total keeps the sum at exactly 256.
                let total = ((hi.min((s + 1) * dst) - lo) * 256 + src / 2) / src;
                if total > done {
                    taps.push((offset + s, (total - done) as u32));
                    done = total;
                }
            }
            ends.push(taps.len());
        }
        Self { taps, ends }
    }

    fn of(&self, d: usize) -> &[(usize, u32)] {
        let start = if d == 0 { 0 } else { self.ends[d - 1] };
        &self.taps[start..self.ends[d]]
    }
}

/// Adds `p * w` to the red/blue and green sums. With weights summing to 256
/// the 16-bit lanes cannot overflow.
#[inline(always)]
fn accumulate(rb: &mut u32, g: &mut u32, p: u32, w: u32) {
    *rb += (p & 0x00ff_00ff) * w;
    *g += ((p >> 8) & 0xff) * w;
}

#[inline(always)]
fn average(rb: u32, g: u32) -> u32 {
    (((rb + 0x0080_0080) >> 8) & 0x00ff_00ff) | ((g + 0x80) & 0xff00)
}

/// Resamples the destination rows from `first` on into `dst`, which holds
/// whole `win_w`-wide rows. Every pixel is the mean of the source area it covers.
fn resample(src: &Pixmap, cols: &Coverage, rows: &Coverage, first: usize, dst: &mut [u32], win_w: usize, left: usize) {
    let width = cols.ends.len();
    // Rows are visited in order, so only the last source row can be needed again.
    let mut cached = None;
    let mut line = vec![0u32; width];
    let mut sums = vec![(0u32, 0u32); width];
    let mut load = |line: &mut [u32], sy: usize| {
        if cached == Some(sy) {
            return;
        }
        cached = Some(sy);
        let src_row = src.row(sy as u32);
        let mut start = 0;
        for (out, &end) in line.iter_mut().zip(&cols.ends) {
            let (mut rb, mut g) = (0, 0);
            for &(sx, w) in &cols.taps[start..end] {
                accumulate(&mut rb, &mut g, src_row[sx], w);
            }
            start = end;
            *out = average(rb, g);
        }
    };
    for (i, row) in dst.chunks_exact_mut(win_w).enumerate() {
        let out = &mut row[left..][..width];
        let taps = rows.of(first + i);
        if let &[(sy, _)] = taps {
            load(&mut line, sy);
            out.copy_from_slice(&line);
            continue;
        }
        sums.fill((0, 0));
        for &(sy, w) in taps {
            load(&mut line, sy);
            for ((rb, g), &p) in sums.iter_mut().zip(&line) {
                accumulate(rb, g, p, w);
            }
        }
        for (d, &(rb, g)) in out.iter_mut().zip(&sums) {
            *d = average(rb, g);
        }
    }
}

/// Resizes a cursor image and its hot spot.
pub fn resize_cursor(shape: &CursorShape, factor: f64) -> CursorShape {
    let (sw, sh) = (usize::from(shape.width), usize::from(shape.height));
    let resized = |n: usize| ((n as f64 * factor).round() as usize).clamp(1, 2048);
    let (dw, dh) = (resized(sw), resized(sh));
    if factor == 1.0 || sw == 0 || sh == 0 || (dw, dh) == (sw, sh) {
        return shape.clone();
    }
    let (cols, rows) = (Coverage::new(0, sw, dw), Coverage::new(0, sh, dh));
    let mut rgba = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        for x in 0..dw {
            // Colours are weighted by alpha so that transparent pixels do not bleed in.
            let (mut sum, mut alpha) = ([0u64; 3], 0u64);
            for &(sy, wy) in rows.of(y) {
                for &(sx, wx) in cols.of(x) {
                    let p = &shape.rgba[(sy * sw + sx) * 4..][..4];
                    let a = u64::from(p[3]) * u64::from(wx * wy);
                    alpha += a;
                    for (s, &c) in sum.iter_mut().zip(p) {
                        *s += u64::from(c) * a;
                    }
                }
            }
            let half = alpha / 2;
            rgba.extend(sum.map(|s| (s + half).checked_div(alpha).unwrap_or(0) as u8));
            rgba.push(((alpha + 0x8000) >> 16) as u8);
        }
    }
    let hot = |h: u16, d: usize| ((f64::from(h) * factor) as usize).min(d - 1) as u16;
    CursorShape { width: dw as u16, height: dh as u16, hot_x: hot(shape.hot_x, dw), hot_y: hot(shape.hot_y, dh), rgba }
}

/// Draws `area` of `src` into `dst` (a `win_w`-wide `0RGB` buffer) at `vp`.
/// Whole-number scales repeat pixels; others are area-averaged.
pub fn blit(src: &Pixmap, area: Area, dst: &mut [u32], win_w: u32, vp: &Viewport) {
    let area = area.clamped(src.width, src.height);
    if vp.width == 0 || vp.height == 0 || area.width == 0 || area.height == 0 {
        dst.fill(BACKGROUND);
        return;
    }
    let (aw, ah) = (area.width as usize, area.height as usize);
    if !vp.width.is_multiple_of(area.width) || !vp.height.is_multiple_of(area.height) {
        blit_resampled(src, area, dst, win_w as usize, vp);
        return;
    }
    // Source column for every destination column of the viewport.
    let xmap: Vec<usize> =
        (0..vp.width as usize).map(|x| area.x as usize + ((x * aw) / vp.width as usize).min(aw - 1)).collect();
    let one_to_one = vp.width == area.width && vp.height == area.height;

    for (y, row) in dst.chunks_exact_mut(win_w as usize).enumerate() {
        if y < vp.y as usize || y >= (vp.y + vp.height) as usize {
            row.fill(BACKGROUND);
            continue;
        }
        let (left, rest) = row.split_at_mut(vp.x as usize);
        let (mid, right) = rest.split_at_mut(vp.width as usize);
        left.fill(BACKGROUND);
        right.fill(BACKGROUND);
        let sy = area.y as usize + ((y - vp.y as usize) * ah / vp.height as usize).min(ah - 1);
        let src_row = src.row(sy as u32);
        if one_to_one {
            let src_row = &src_row[area.x as usize..][..aw];
            for (d, s) in mid.iter_mut().zip(src_row) {
                *d = s & 0x00ff_ffff;
            }
        } else {
            for (d, &sx) in mid.iter_mut().zip(&xmap) {
                *d = src_row[sx] & 0x00ff_ffff;
            }
        }
    }
}

fn blit_resampled(src: &Pixmap, area: Area, dst: &mut [u32], win_w: usize, vp: &Viewport) {
    let (left, top) = (vp.x as usize, vp.y as usize);
    let (width, height) = (vp.width as usize, vp.height as usize);
    let cols = Coverage::new(area.x as usize, area.width as usize, width);
    let rows = Coverage::new(area.y as usize, area.height as usize, height);

    let (above, rest) = dst.split_at_mut(top * win_w);
    let (picture, below) = rest.split_at_mut(height * win_w);
    above.fill(BACKGROUND);
    below.fill(BACKGROUND);
    for row in picture.chunks_exact_mut(win_w) {
        row[..left].fill(BACKGROUND);
        row[left + width..].fill(BACKGROUND);
    }
    resample(src, &cols, &rows, 0, picture, win_w, left);
}

/// Alpha-blends the guest cursor (hot spot at surface position `gx, gy`) over the frame.
#[allow(clippy::too_many_arguments)]
pub fn draw_cursor(
    dst: &mut [u32],
    win_w: u32,
    win_h: u32,
    vp: &Viewport,
    area: Area,
    shape: &CursorShape,
    gx: i32,
    gy: i32,
) {
    let gx = f64::from(gx) - f64::from(area.x);
    let gy = f64::from(gy) - f64::from(area.y);
    let ox = f64::from(vp.x) + (gx - f64::from(shape.hot_x)) * vp.scale;
    let oy = f64::from(vp.y) + (gy - f64::from(shape.hot_y)) * vp.scale;
    let (cw, ch) = (usize::from(shape.width), usize::from(shape.height));
    let (dw, dh) = ((cw as f64 * vp.scale).round() as i64, (ch as f64 * vp.scale).round() as i64);
    for y in 0..dh {
        let wy = oy as i64 + y;
        if wy < 0 || wy >= i64::from(win_h) {
            continue;
        }
        let sy = ((y as f64 / vp.scale) as usize).min(ch - 1);
        for x in 0..dw {
            let wx = ox as i64 + x;
            if wx < 0 || wx >= i64::from(win_w) {
                continue;
            }
            let sx = ((x as f64 / vp.scale) as usize).min(cw - 1);
            let px = &shape.rgba[(sy * cw + sx) * 4..][..4];
            let a = u32::from(px[3]);
            if a == 0 {
                continue;
            }
            let d = &mut dst[wy as usize * win_w as usize + wx as usize];
            let old = *d;
            let blend = |s: u8, shift: u32| ((u32::from(s) * a + ((old >> shift) & 0xff) * (255 - a)) / 255) << shift;
            *d = blend(px[0], 16) | blend(px[1], 8) | blend(px[2], 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spice_session::PixelFormat;

    #[test]
    fn letterbox_and_mapping() {
        let vp = Viewport::fit(100, 50, 400, 400);
        assert_eq!((vp.x, vp.y, vp.width, vp.height), (0, 100, 400, 200));
        assert_eq!(vp.to_guest(200.0, 200.0, Area::whole(100, 50)), (50, 25));
        assert_eq!(vp.to_guest(-5.0, 0.0, Area::whole(100, 50)), (0, 0));
        // with an offset area, positions are reported in surface coordinates
        let area = Area { x: 10, y: 20, width: 100, height: 50 };
        assert_eq!(vp.to_guest(0.0, 100.0, area), (10, 20));
    }

    #[test]
    fn nearly_whole_scales_snap() {
        let vp = Viewport::fit(3840, 2160, 3846, 2161);
        assert_eq!((vp.x, vp.y, vp.width, vp.height, vp.scale), (3, 0, 3840, 2160, 1.0));
        assert_eq!(vp.to_guest(3.0, 0.0, Area::whole(3840, 2160)), (0, 0));
        assert_eq!(vp.to_guest(3845.0, 2160.0, Area::whole(3840, 2160)), (3839, 2159));
        assert_eq!(Viewport::fit(1000, 500, 2001, 1001).scale, 2.0);
        assert_eq!(Viewport::fit(100, 100, 150, 150).scale, 1.5);
        assert_eq!(Viewport::fit(100, 100, 99, 99).scale, 0.99);
    }

    fn scaled(src: &Pixmap, w: u32, h: u32) -> Vec<u32> {
        let mut dst = vec![0; (w * h) as usize];
        blit(src, Area::whole(src.width, src.height), &mut dst, w, &Viewport::fit(src.width, src.height, w, h));
        dst
    }

    #[test]
    fn fractional_scales_average() {
        // 1.5x: the middle pixel covers half of each source pixel
        let src = Pixmap::from_data(2, 2, PixelFormat::Xrgb32, vec![0xff00_0000, 0xffff_ffff, 0, 0x00ff_ffff]);
        assert_eq!(scaled(&src, 3, 3), [0, 0x80_8080, 0xff_ffff].repeat(3));
        // 0.5x: the mean of four pixels
        let src = Pixmap::from_data(2, 2, PixelFormat::Xrgb32, vec![0xff_0000, 0x00_ff00, 0x00_00ff, 0]);
        assert_eq!(scaled(&src, 1, 1), [0x40_4040]);
        // flat colours stay exact, including the extremes
        for colour in [0xff_ffff, 0x12_3456, 0] {
            let src = Pixmap::from_data(70, 70, PixelFormat::Xrgb32, vec![colour; 4900]);
            for size in [1, 9, 33, 69, 101, 187] {
                assert!(scaled(&src, size, size).iter().all(|&p| p == colour), "{colour:x} at {size}");
            }
        }
    }

    #[test]
    fn resampling_draws_borders_and_offsets() {
        // the right 2x2 of a 3x2 surface, at 1.5x in a 5x4 window
        let src = Pixmap::from_data(3, 2, PixelFormat::Xrgb32, vec![9, 5, 5, 9, 5, 5]);
        let vp = Viewport { x: 1, y: 1, width: 3, height: 3, scale: 1.5 };
        let mut dst = vec![0; 5 * 5];
        blit(&src, Area { x: 1, y: 0, width: 2, height: 2 }, &mut dst, 5, &vp);
        let b = BACKGROUND;
        let (edge, mid) = ([b; 5], [b, 5, 5, 5, b]);
        assert_eq!(dst, [edge, mid, mid, mid, edge].concat());
    }

    #[test]
    fn cursor_resizing() {
        // opaque red left half, transparent (but white) right half
        let row = [[255, 0, 0, 255], [255, 0, 0, 255], [255, 255, 255, 0], [255, 255, 255, 0]].concat();
        let shape = CursorShape { width: 4, height: 4, hot_x: 3, hot_y: 2, rgba: row.repeat(4) };
        let half = resize_cursor(&shape, 0.5);
        assert_eq!((half.width, half.height, half.hot_x, half.hot_y), (2, 2, 1, 1));
        assert_eq!(half.rgba, [255, 0, 0, 255, 0, 0, 0, 0].repeat(2));
        // a pixel on the edge is half transparent and still pure red
        let third = resize_cursor(&shape, 0.75);
        assert_eq!((third.width, third.rgba.len()), (3, 36));
        assert_eq!(third.rgba[4..7], [255, 0, 0]);
        assert!((127..=129).contains(&third.rgba[7]));
        assert_eq!(resize_cursor(&shape, 1.0), shape);
        // opaque cursors stay opaque
        let solid = CursorShape { width: 31, height: 31, hot_x: 0, hot_y: 0, rgba: vec![255; 31 * 31 * 4] };
        for factor in [0.25, 0.3, 0.5, 0.77, 1.3, 4.0] {
            assert!(resize_cursor(&solid, factor).rgba.iter().all(|&b| b == 255), "{factor}");
        }
        let double = resize_cursor(&shape, 2.0);
        assert_eq!((double.width, double.hot_x, double.rgba.len()), (8, 6, 256));
    }

    #[test]
    fn blit_two_x() {
        let src = Pixmap::from_data(2, 1, PixelFormat::Xrgb32, vec![0xff11_1111, 0x0022_2222]);
        let mut dst = vec![0; 4 * 2];
        blit(&src, Area::whole(2, 1), &mut dst, 4, &Viewport::fit(2, 1, 4, 2));
        assert_eq!(dst, vec![0x111111, 0x111111, 0x222222, 0x222222, 0x111111, 0x111111, 0x222222, 0x222222]);
    }

    #[test]
    fn blit_crops_to_area() {
        // 3x2 surface; only the top-left 2x1 area is the monitor
        let src = Pixmap::from_data(3, 2, PixelFormat::Xrgb32, vec![1, 2, 9, 9, 9, 9]);
        let area = Area { x: 0, y: 0, width: 2, height: 1 };
        let mut dst = vec![0; 2];
        blit(&src, area, &mut dst, 2, &Viewport::fit(2, 1, 2, 1));
        assert_eq!(dst, vec![1, 2]);
        // an area larger than the surface is clamped instead of panicking
        let mut dst = vec![0; 4];
        blit(&src, Area::whole(10, 10), &mut dst, 2, &Viewport::fit(10, 10, 2, 2));
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use spice_session::PixelFormat;

    /// `cargo test --release -p spice-viewer bench_blit -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark"]
    fn bench_blit() {
        let (gw, gh) = (1938u32, 1216u32);
        let src = Pixmap::from_data(gw, gh, PixelFormat::Xrgb32, (0..gw * gh).collect());
        for (ww, wh) in [(1938u32, 1216u32), (3876, 2432), (3456, 2168), (1500, 941)] {
            let mut dst = vec![0u32; (ww * wh) as usize];
            let vp = Viewport::fit(gw, gh, ww, wh);
            let start = std::time::Instant::now();
            for _ in 0..20 {
                blit(&src, Area::whole(gw, gh), &mut dst, ww, &vp);
            }
            println!("blit {gw}x{gh} -> {ww}x{wh}: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0 / 20.0);
            let start = std::time::Instant::now();
            for _ in 0..20 {
                let copy = dst.clone();
                std::hint::black_box(copy);
            }
            println!("  full-frame copy: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0 / 20.0);
        }
    }
}
