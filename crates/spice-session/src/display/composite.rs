//! Render-style compositing for `DRAW_COMPOSITE`, following pixman: a source
//! and an optional mask, each with an affine transform, filter and repeat
//! mode, combined with the destination by a Porter–Duff or blend operator.
//! All pixels are premultiplied ARGB.

use spice_codecs::{PixelFormat, Pixmap};
use spice_proto::msg::display::{Point, Rect, Transform};

use super::canvas::{fetch, store};

/// Render operators the X11 QXL driver sends (pixman numbering).
pub(crate) fn supported(op: u8) -> bool {
    matches!(op, 0..=13 | 0x30..=0x3e)
}

/// A source or mask image as seen by the compositor.
#[derive(Debug)]
pub(crate) struct Picture<'a> {
    pub image: &'a Pixmap,
    /// Where `image` (possibly a crop) starts within the whole picture.
    pub offset: Point,
    /// Size of the whole picture, for repeat modes.
    pub size: (u32, u32),
    /// Format to read pixels as (an opaque override turns ARGB into xRGB).
    pub format: PixelFormat,
    pub transform: Option<Transform>,
    pub filter: u32,
    pub repeat: u32,
    /// Picture position of the destination's top-left corner.
    pub origin: Point,
}

impl Picture<'_> {
    /// The pixel at destination offset `(u, v)` from the drawing's top left.
    fn sample(&self, u: i64, v: i64) -> u32 {
        let (u, v) = (u + i64::from(self.origin.x), v + i64::from(self.origin.y));
        let Some(t) = self.transform else { return self.pixel(u, v) };
        // Pixel centres in 16.16 fixed point, transformed with rounding.
        let (px, py) = ((u << 16) + 0x8000, (v << 16) + 0x8000);
        let row =
            |a: i32, b: i32, c: i32| (i64::from(a) * px + i64::from(b) * py + (i64::from(c) << 16) + 0x8000) >> 16;
        let (tx, ty) = (row(t[0], t[1], t[2]), row(t[3], t[4], t[5]));
        if matches!(self.filter, 1 | 2 | 4) {
            self.bilinear(tx - 0x8000, ty - 0x8000)
        } else {
            self.pixel((tx - 1) >> 16, (ty - 1) >> 16)
        }
    }

    fn bilinear(&self, x: i64, y: i64) -> u32 {
        let (x0, y0) = (x >> 16, y >> 16);
        // 7 bits of weight, as in pixman.
        let (dx, dy) = ((((x >> 9) & 0x7f) << 1) as u64, (((y >> 9) & 0x7f) << 1) as u64);
        let (tl, tr) = (self.pixel(x0, y0), self.pixel(x0 + 1, y0));
        let (bl, br) = (self.pixel(x0, y0 + 1), self.pixel(x0 + 1, y0 + 1));
        let wbr = dx * dy;
        let wtr = (dx << 8) - wbr;
        let wbl = (dy << 8) - wbr;
        let wtl = 65536 - (dx << 8) - (dy << 8) + wbr;
        let ch = |s: u32| {
            let c = |p: u32| u64::from((p >> s) & 0xff);
            ((c(tl) * wtl + c(tr) * wtr + c(bl) * wbl + c(br) * wbr) >> 16) as u32
        };
        (ch(24) << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
    }

    /// A whole-pixel read with the repeat mode applied; 0 outside with no repeat.
    fn pixel(&self, x: i64, y: i64) -> u32 {
        let (w, h) = (i64::from(self.size.0), i64::from(self.size.1));
        let wrap = |c: i64, n: i64| -> Option<i64> {
            match self.repeat {
                1 => Some(c.rem_euclid(n)),
                2 => Some(c.clamp(0, n - 1)),
                3 => {
                    let m = c.rem_euclid(2 * n);
                    Some(if m >= n { 2 * n - 1 - m } else { m })
                }
                _ => (0..n).contains(&c).then_some(c),
            }
        };
        let (Some(x), Some(y)) = (wrap(x, w), wrap(y, h)) else { return 0 };
        let (ix, iy) = (x - i64::from(self.offset.x), y - i64::from(self.offset.y));
        if ix < 0 || iy < 0 || ix >= i64::from(self.image.width) || iy >= i64::from(self.image.height) {
            return 0;
        }
        fetch(self.format, self.image.data[iy as usize * self.image.width as usize + ix as usize])
    }
}

/// The mask of a composite: a picture whose alpha (or, with component alpha,
/// each channel) scales the source.
#[derive(Debug)]
pub(crate) struct Mask<'a> {
    pub picture: Picture<'a>,
    pub component_alpha: bool,
}

/// Composites onto `area` of `dst`. `dest_opaque` reads the destination as if
/// it had no alpha.
pub(crate) fn draw(
    dst: &mut Pixmap,
    area: &Rect,
    bbox: &Rect,
    op: u8,
    src: &Picture<'_>,
    mask: Option<&Mask<'_>>,
    dest_opaque: bool,
) {
    let (w, format) = (dst.width as usize, dst.format);
    let read_format = if dest_opaque { PixelFormat::Xrgb32 } else { format };
    // Component alpha needs colour channels; an A8 mask has none.
    let component_alpha = mask.is_some_and(|m| m.component_alpha && m.picture.format != PixelFormat::A8);
    for y in area.top..area.bottom {
        let v = i64::from(y) - i64::from(bbox.top);
        let row = &mut dst.data[y as usize * w..][..w];
        for x in area.left..area.right {
            let u = i64::from(x) - i64::from(bbox.left);
            let s = channels(src.sample(u, v));
            let m = mask.map(|m| (channels(m.picture.sample(u, v)), component_alpha));
            let d = &mut row[x as usize];
            *d = store(format, pack(combine(op, s, m, channels(fetch(read_format, *d)))));
        }
    }
}

type Argb = [u32; 4];

fn channels(p: u32) -> Argb {
    [p >> 24, (p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff]
}

fn pack(c: Argb) -> u32 {
    (c[0] << 24) | (c[1] << 16) | (c[2] << 8) | c[3]
}

/// `a * b / 255`, rounded.
#[inline]
fn mul(a: u32, b: u32) -> u32 {
    let t = a * b + 0x80;
    ((t >> 8) + t) >> 8
}

/// Combines one pixel. Returns the new destination pixel.
fn combine(op: u8, s: Argb, mask: Option<(Argb, bool)>, d: Argb) -> Argb {
    // Masked source and per-channel source alpha.
    let (s, sa) = match mask {
        None => (s, [s[0]; 4]),
        Some((m, false)) => {
            let s = s.map(|c| mul(c, m[0]));
            (s, [s[0]; 4])
        }
        Some((m, true)) => {
            let sa = [mul(s[0], m[0]), mul(s[0], m[1]), mul(s[0], m[2]), mul(s[0], m[3])];
            (std::array::from_fn(|i| mul(s[i], m[i])), sa)
        }
    };
    if op >= 0x30 {
        return blend(op, s, sa, d);
    }
    let da = d[0];
    std::array::from_fn(|i| {
        if op == 13 {
            // Saturate: scale the source down so it fits in what is left of the destination.
            let room = 255 - da;
            let s = if sa[i] > room { mul(s[i], (room * 255 + sa[i] / 2) / sa[i]) } else { s[i] };
            return (s + d[i]).min(255);
        }
        let fa = match op {
            1 | 3 | 12 => 255,
            5 | 9 => da,
            4 | 7 | 10 | 11 => 255 - da,
            _ => 0,
        };
        let fb = match op {
            2 | 4 | 12 => 255,
            6 | 10 => sa[i],
            3 | 8 | 9 | 11 => 255 - sa[i],
            _ => 0,
        };
        (mul(s[i], fa) + mul(d[i], fb)).min(255)
    })
}

/// PDF blend modes (separable and HSL), computed in floating point like pixman.
fn blend(op: u8, s: Argb, sa: Argb, d: Argb) -> Argb {
    let f = |v: u32| v as f32 / 255.0;
    let (sf, saf, df) = (s.map(f), sa.map(f), d.map(f));
    let da = df[0];
    let mut out = [0f32; 4];
    out[0] = saf[0] + da - saf[0] * da;
    if op >= 0x3b {
        // Non-separable modes use the unified source alpha.
        let a = saf[0];
        let src = [sf[1], sf[2], sf[3]];
        let dst = [df[1], df[2], df[3]];
        let res = hsl(op, src, a, dst, da);
        for i in 0..3 {
            out[i + 1] = (1.0 - a) * dst[i] + (1.0 - da) * src[i] + res[i];
        }
    } else {
        for i in 1..4 {
            let (sc, a, dc) = (sf[i], saf[i], df[i]);
            out[i] = (1.0 - a) * dc + (1.0 - da) * sc + separable(op, sc, a, dc, da);
        }
    }
    out.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32)
}

/// The blend term `sa * da * B(d / da, s / sa)` of a separable mode.
fn separable(op: u8, s: f32, sa: f32, d: f32, da: f32) -> f32 {
    match op {
        0x30 => s * d,
        0x31 => s * da + d * sa - s * d,
        0x32 | 0x37 => {
            // Overlay is hard light with source and destination swapped.
            let (s, sa, d, da) = if op == 0x32 { (d, da, s, sa) } else { (s, sa, d, da) };
            if 2.0 * s < sa { 2.0 * s * d } else { sa * da - 2.0 * (da - d) * (sa - s) }
        }
        0x33 => (s * da).min(d * sa),
        0x34 => (s * da).max(d * sa),
        0x35 => {
            if d == 0.0 {
                0.0
            } else if sa * d >= da * (sa - s) || sa - s == 0.0 {
                da * sa
            } else {
                sa * (d * sa) / (sa - s)
            }
        }
        0x36 => {
            if d >= da {
                da * sa
            } else if sa * da - sa * d >= da * s || s == 0.0 {
                0.0
            } else {
                sa * (da - sa * (da - d) / s)
            }
        }
        0x38 => {
            if da == 0.0 {
                d * sa
            } else if 2.0 * s < sa {
                d * sa - d * (da - d) * (sa - 2.0 * s) / da
            } else if 4.0 * d <= da {
                d * sa + (2.0 * s - sa) * d * ((16.0 * d / da - 12.0) * d / da + 3.0)
            } else {
                d * sa + ((d * da).sqrt() - d) * (2.0 * s - sa)
            }
        }
        0x39 => (s * da - d * sa).abs(),
        0x3a => s * da + d * sa - 2.0 * d * s,
        _ => 0.0,
    }
}

type Rgb = [f32; 3];

fn lum(c: Rgb) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn sat(c: Rgb) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_lum(c: Rgb, alpha: f32, l: f32) -> Rgb {
    let delta = l - lum(c);
    let mut c = c.map(|v| v + delta);
    let l = lum(c);
    let (min, max) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
    if min < 0.0 {
        c = if l - min == 0.0 { [0.0; 3] } else { c.map(|v| l + (v - l) * l / (l - min)) };
    }
    if max > alpha {
        c = if max - l == 0.0 { [alpha; 3] } else { c.map(|v| l + (v - l) * (alpha - l) / (max - l)) };
    }
    c
}

fn set_sat(c: Rgb, s: f32) -> Rgb {
    let mut idx = [0, 1, 2];
    idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
    let [lo, mid, hi] = idx;
    let mut out = [0.0; 3];
    if c[hi] - c[lo] > 0.0 {
        out[mid] = (c[mid] - c[lo]) * s / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out
}

/// Hue, saturation, color and luminosity, premultiplied as in pixman.
fn hsl(op: u8, s: Rgb, sa: f32, d: Rgb, da: f32) -> Rgb {
    let scale = |c: Rgb, k: f32| c.map(|v| v * k);
    match op {
        0x3b => set_lum(set_sat(scale(s, da), sat(d) * sa), sa * da, lum(d) * sa),
        0x3c => set_lum(set_sat(scale(d, sa), sat(s) * da), sa * da, lum(d) * sa),
        0x3d => set_lum(scale(s, da), sa * da, lum(d) * sa),
        _ => set_lum(scale(d, sa), sa * da, lum(s) * da),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(image: &Pixmap) -> Picture<'_> {
        Picture {
            image,
            offset: Point::default(),
            size: (image.width, image.height),
            format: image.format,
            transform: None,
            filter: 0,
            repeat: 1,
            origin: Point::default(),
        }
    }

    #[test]
    fn porter_duff_operators() {
        let s = [0x80, 0x80, 0, 0]; // half-transparent red
        let d = [0xff, 0, 0, 0xff]; // opaque blue
        assert_eq!(combine(0, s, None, d), [0; 4]);
        assert_eq!(combine(1, s, None, d), s);
        assert_eq!(combine(2, s, None, d), d);
        assert_eq!(combine(3, s, None, d), [0xff, 0x80, 0, 0x7f]);
        assert_eq!(combine(5, s, None, d), s); // IN an opaque destination
        assert_eq!(combine(7, s, None, d), [0; 4]);
        assert_eq!(combine(8, s, None, d), [0x7f, 0, 0, 0x7f]);
        assert_eq!(combine(12, [0x80, 0x90, 0, 0], None, [0x90, 0x90, 0, 0]), [0xff, 0xff, 0, 0]);
        // Saturate only adds what fits: room for 0x3f of 0x80 source alpha.
        assert_eq!(combine(13, [0x80, 0x80, 0x40, 0], None, [0xc0, 0, 0, 0]), [0xff, 0x3f, 0x20, 0]);
    }

    #[test]
    fn masks_unified_and_per_component() {
        let s = [0xff, 0xff, 0xff, 0xff];
        let d = [0xff, 0, 0, 0];
        let m = [0x80, 0xff, 0, 0x80];
        assert_eq!(combine(3, s, Some((m, false)), d), [0xff, 0x80, 0x80, 0x80]);
        assert_eq!(combine(3, s, Some((m, true)), d), [0xff, 0xff, 0, 0x80]);
    }

    #[test]
    fn blend_modes() {
        let grey = [0xff, 0x80, 0x80, 0x80];
        let white = [0xff; 4];
        assert_eq!(combine(0x30, grey, None, white), grey); // multiply
        assert_eq!(combine(0x31, grey, None, [0xff, 0, 0, 0]), grey); // screen
        assert_eq!(combine(0x33, grey, None, white), grey); // darken
        assert_eq!(combine(0x39, white, None, grey), [0xff, 0x7f, 0x7f, 0x7f]); // difference
        // Luminosity of grey onto red keeps the hue of red.
        let r = combine(0x3e, grey, None, [0xff, 0xff, 0, 0]);
        assert!(r[1] > r[2] && r[2] == r[3], "{r:?}");
        // Transparent source leaves the destination alone in every mode.
        for op in 0x30..=0x3e {
            assert_eq!(combine(op, [0; 4], None, [0xff, 0x12, 0x34, 0x56]), [0xff, 0x12, 0x34, 0x56], "op {op:#x}");
        }
    }

    #[test]
    fn repeat_modes() {
        let img = Pixmap::from_data(3, 1, PixelFormat::Argb32, vec![1, 2, 3]);
        let mut p = solid(&img);
        let row = |p: &Picture<'_>| (-3..6).map(|x| p.pixel(x, 0)).collect::<Vec<_>>();
        p.repeat = 0;
        assert_eq!(row(&p), [0, 0, 0, 1, 2, 3, 0, 0, 0]);
        p.repeat = 1;
        assert_eq!(row(&p), [1, 2, 3, 1, 2, 3, 1, 2, 3]);
        p.repeat = 2;
        assert_eq!(row(&p), [1, 1, 1, 1, 2, 3, 3, 3, 3]);
        p.repeat = 3;
        assert_eq!(row(&p), [3, 2, 1, 1, 2, 3, 3, 2, 1]);
    }

    #[test]
    fn transforms_and_filters() {
        let img = Pixmap::from_data(2, 1, PixelFormat::Argb32, vec![0xff00_0000, 0xffff_ffff]);
        let mut p = solid(&img);
        p.repeat = 2;
        // Scale by 1/2 (sample every other source pixel) and by 2.
        p.transform = Some([0x20000, 0, 0, 0, 0x10000, 0]);
        assert_eq!((p.sample(0, 0), p.sample(1, 0)), (0xff00_0000, 0xffff_ffff));
        p.transform = Some([0x8000, 0, 0, 0, 0x10000, 0]);
        assert_eq!(
            (0..4).map(|u| p.sample(u, 0)).collect::<Vec<_>>(),
            [0xff00_0000, 0xff00_0000, 0xffff_ffff, 0xffff_ffff]
        );
        // Bilinear halfway between black and white.
        p.filter = 4;
        p.transform = Some([0x10000, 0, 0x8000, 0, 0x10000, 0]);
        assert_eq!(p.sample(0, 0), 0xff7f_7f7f);
    }

    #[test]
    fn draw_uses_origins_and_dest_format() {
        let src = Pixmap::from_data(1, 1, PixelFormat::Argb32, vec![0x8080_0000]);
        let mask = Pixmap::from_data(2, 1, PixelFormat::A8, vec![0xff00_0000, 0]);
        let mut dst = Pixmap::from_data(3, 1, PixelFormat::Xrgb32, vec![0x0000_00ff; 3]);
        let mut m = solid(&mask);
        m.repeat = 0;
        m.origin = Point { x: -1, y: 0 };
        let mask = Mask { picture: m, component_alpha: true };
        draw(&mut dst, &Rect::new(0, 0, 3, 1), &Rect::new(0, 0, 3, 1), 3, &solid(&src), Some(&mask), false);
        // Only the pixel under the mask's opaque texel changes; A8 masks ignore component alpha.
        assert_eq!(dst.data, vec![0xff00_00ff, 0xff80_007f, 0xff00_00ff]);
    }
}
