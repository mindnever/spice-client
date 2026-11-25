//! Scaling the visible part of the guest framebuffer into the window buffer.

use spice_session::{CursorShape, Pixmap};

const BACKGROUND: u32 = 0x0020_2020;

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

/// Draws `area` of `src` into `dst` (a `win_w`-wide `0RGB` buffer) at `vp`,
/// nearest neighbour.
pub fn blit(src: &Pixmap, area: Area, dst: &mut [u32], win_w: u32, vp: &Viewport) {
    let area = area.clamped(src.width, src.height);
    if vp.width == 0 || vp.height == 0 || area.width == 0 || area.height == 0 {
        dst.fill(BACKGROUND);
        return;
    }
    let (aw, ah) = (area.width as usize, area.height as usize);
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
        for (ww, wh) in [(1938u32, 1216u32), (3876, 2432)] {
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
