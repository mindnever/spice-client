//! Software rasterisation of SPICE drawing commands onto a [`Pixmap`].
//!
//! Every operation draws into `area`, one clip rectangle already intersected
//! with the command's bounding box and the surface bounds. Source coordinates
//! are derived from the position relative to the bounding box (`bbox`), so a
//! command split over several clip rectangles samples its source consistently.

use spice_codecs::{PixelFormat, Pixmap};
use spice_proto::msg::display::{Clip, Point, Rect, ropd};

const OPAQUE: u32 = 0xff00_0000;
const RGB: u32 = 0x00ff_ffff;

/// The rectangles a command may touch: `bbox ∩ clip ∩ surface`.
pub(crate) fn clip_rects(bbox: &Rect, clip: &Clip, width: u32, height: u32) -> Vec<Rect> {
    let bounds = bbox.intersect(&Rect::new(0, 0, width as i32, height as i32));
    match clip {
        Clip::None => vec![bounds],
        Clip::Rects(rects) => rects.iter().map(|r| r.intersect(&bounds)).collect(),
    }
    .into_iter()
    .filter(|r| !r.is_empty())
    .collect()
}

/// A 1-bit mask: drawing happens only where the mask bit is set.
#[derive(Debug)]
pub(crate) struct Mask {
    pub width: u32,
    pub height: u32,
    pub bits: Vec<bool>,
    /// Mask coordinates of the bbox origin.
    pub pos: Point,
    pub invert: bool,
}

impl Mask {
    /// Whether the mask lets the command draw at `(x, y)`. Outside the mask
    /// image nothing is drawn, inverted or not.
    #[inline]
    pub(crate) fn allows(&self, bbox: &Rect, x: i32, y: i32) -> bool {
        let mx = i64::from(x) - i64::from(bbox.left) + i64::from(self.pos.x);
        let my = i64::from(y) - i64::from(bbox.top) + i64::from(self.pos.y);
        if mx < 0 || my < 0 || mx >= i64::from(self.width) || my >= i64::from(self.height) {
            return false;
        }
        self.bits[my as usize * self.width as usize + mx as usize] != self.invert
    }
}

/// Rewrites a `ropd` descriptor so that `INVERS_SRC` refers to the operand
/// named by `src_bit` and `INVERS_DEST` to the one named by `dst_bit`. Each
/// command picks its operands: fills use (brush, dest), copies (src, dest),
/// the brush pass of an opaque draw (brush, src).
pub(crate) fn ropd_for(desc: u16, src_bit: u16, dst_bit: u16) -> u16 {
    let mut out = desc & !(ropd::INVERS_SRC | ropd::INVERS_BRUSH | ropd::INVERS_DEST);
    if desc & src_bit != 0 {
        out |= ropd::INVERS_SRC;
    }
    if desc & dst_bit != 0 {
        out |= ropd::INVERS_DEST;
    }
    out
}

/// Applies a raster operation (descriptor normalised by [`ropd_for`]) to all
/// 32 bits of a source and destination pixel.
#[inline]
pub(crate) fn rop(desc: u16, src: u32, dst: u32) -> u32 {
    let s = if desc & ropd::INVERS_SRC != 0 { !src } else { src };
    let d = if desc & ropd::INVERS_DEST != 0 { !dst } else { dst };
    let r = if desc & ropd::OP_PUT != 0 {
        s
    } else if desc & ropd::OP_OR != 0 {
        s | d
    } else if desc & ropd::OP_AND != 0 {
        s & d
    } else if desc & ropd::OP_XOR != 0 {
        s ^ d
    } else {
        return if desc & ropd::OP_BLACKNESS != 0 {
            0
        } else if desc & ropd::OP_WHITENESS != 0 {
            u32::MAX
        } else if desc & ropd::OP_INVERS != 0 {
            !dst
        } else {
            src
        };
    };
    if desc & ropd::INVERS_RES != 0 { !r } else { r }
}

/// Applies a ternary raster operation: `code` is the truth table indexed by
/// (pattern, source, destination) bits, as in GDI.
#[inline]
pub(crate) fn rop3(code: u8, p: u32, s: u32, d: u32) -> u32 {
    let mut r = 0;
    for bit in 0..8 {
        if code >> bit & 1 != 0 {
            let p = if bit & 4 != 0 { p } else { !p };
            let s = if bit & 2 != 0 { s } else { !s };
            let d = if bit & 1 != 0 { d } else { !d };
            r |= p & s & d;
        }
    }
    r
}

fn is_plain_put(desc: u16) -> bool {
    desc & !ropd::OP_PUT == 0
}

/// A pixel as read from an image of `format`: alpha is 0xff where the format
/// has none, and A8 images keep only their alpha.
#[inline]
pub(crate) fn fetch(format: PixelFormat, p: u32) -> u32 {
    match format {
        PixelFormat::Xrgb32 => p | OPAQUE,
        PixelFormat::Argb32 => p,
        PixelFormat::A8 => p & OPAQUE,
    }
}

/// A pixel as stored in a surface of `format`.
#[inline]
pub(crate) fn store(format: PixelFormat, p: u32) -> u32 {
    match format {
        PixelFormat::Xrgb32 => p | OPAQUE,
        PixelFormat::Argb32 => p,
        PixelFormat::A8 => p & OPAQUE,
    }
}

/// Source pixel as it should be written to a surface (xRGB sources are opaque).
#[inline]
fn opaque_if_xrgb(src: &Pixmap, p: u32) -> u32 {
    if src.format == PixelFormat::Xrgb32 { p | OPAQUE } else { p }
}

/// A brush resolved for drawing.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Paint<'a> {
    Solid(u32),
    /// An image repeated over the surface, with its origin at `origin`.
    Tile {
        image: &'a Pixmap,
        origin: Point,
    },
}

impl Paint<'_> {
    #[inline]
    pub(crate) fn at(&self, x: i32, y: i32) -> u32 {
        match *self {
            Paint::Solid(c) => c,
            Paint::Tile { image, origin } => {
                let px = (i64::from(x) - i64::from(origin.x)).rem_euclid(i64::from(image.width));
                let py = (i64::from(y) - i64::from(origin.y)).rem_euclid(i64::from(image.height));
                opaque_if_xrgb(image, image.data[py as usize * image.width as usize + px as usize])
            }
        }
    }
}

/// Maps a destination pixel to source coordinates (nearest neighbour).
#[derive(Debug, Clone, Copy)]
struct Sampler {
    bbox: Rect,
    src: Rect,
}

impl Sampler {
    fn unscaled(&self) -> bool {
        self.bbox.width() == self.src.width() && self.bbox.height() == self.src.height()
    }

    #[inline]
    fn x(&self, x: i32) -> i32 {
        let bw = i64::from(self.bbox.width().max(1));
        self.src.left + ((i64::from(x - self.bbox.left) * i64::from(self.src.width())) / bw) as i32
    }

    #[inline]
    fn y(&self, y: i32) -> i32 {
        let bh = i64::from(self.bbox.height().max(1));
        self.src.top + ((i64::from(y - self.bbox.top) * i64::from(self.src.height())) / bh) as i32
    }
}

/// Reads a source pixel, or `None` outside the source image.
#[inline]
fn sample(src: &Pixmap, x: i32, y: i32) -> Option<u32> {
    (x >= 0 && y >= 0 && (x as u32) < src.width && (y as u32) < src.height)
        .then(|| src.data[y as usize * src.width as usize + x as usize])
}

/// Visits every destination pixel of `area` allowed by `mask`, then stores
/// the pixel in the surface's format.
#[inline]
fn for_each(dst: &mut Pixmap, area: &Rect, bbox: &Rect, mask: Option<&Mask>, mut f: impl FnMut(i32, i32, &mut u32)) {
    let w = dst.width as usize;
    let format = dst.format;
    for y in area.top..area.bottom {
        let row = &mut dst.data[y as usize * w..][..w];
        for x in area.left..area.right {
            if mask.is_none_or(|m| m.allows(bbox, x, y)) {
                let d = &mut row[x as usize];
                f(x, y, d);
                *d = store(format, *d);
            }
        }
    }
}

/// Solid fill; `desc` is normalised by [`ropd_for`].
pub(crate) fn fill(dst: &mut Pixmap, area: &Rect, bbox: &Rect, color: u32, desc: u16, mask: Option<&Mask>) {
    if mask.is_none() && is_plain_put(desc) {
        let color = store(dst.format, color);
        let w = dst.width as usize;
        for y in area.top..area.bottom {
            dst.data[y as usize * w..][area.left as usize..area.right as usize].fill(color);
        }
        return;
    }
    for_each(dst, area, bbox, mask, |_, _, d| *d = rop(desc, color, *d));
}

/// Fill with a solid or tiled brush; `desc` is normalised by [`ropd_for`].
pub(crate) fn fill_paint(dst: &mut Pixmap, area: &Rect, bbox: &Rect, paint: Paint<'_>, desc: u16, mask: Option<&Mask>) {
    match paint {
        Paint::Solid(c) => fill(dst, area, bbox, c, desc, mask),
        paint => for_each(dst, area, bbox, mask, |x, y, d| *d = rop(desc, paint.at(x, y), *d)),
    }
}

/// Image blit with raster operation (normalised by [`ropd_for`]) and optional scaling.
pub(crate) fn copy(
    dst: &mut Pixmap,
    area: &Rect,
    bbox: &Rect,
    src: &Pixmap,
    src_area: &Rect,
    desc: u16,
    mask: Option<&Mask>,
) {
    let s = Sampler { bbox: *bbox, src: *src_area };
    if mask.is_none() && is_plain_put(desc) && s.unscaled() && dst.format != PixelFormat::A8 {
        copy_rows(dst, area, bbox, src, src_area);
        return;
    }
    for_each(dst, area, bbox, mask, |x, y, d| {
        if let Some(p) = sample(src, s.x(x), s.y(y)) {
            *d = rop(desc, opaque_if_xrgb(src, p), *d);
        }
    });
}

/// Fast path: 1:1 copy using row slices.
fn copy_rows(dst: &mut Pixmap, area: &Rect, bbox: &Rect, src: &Pixmap, src_area: &Rect) {
    let dx = src_area.left - bbox.left;
    let dy = src_area.top - bbox.top;
    // Clamp to the part of `area` whose source lies inside the source image.
    let area = area.intersect(&Rect::new(-dx, -dy, src.width as i32 - dx, src.height as i32 - dy));
    if area.is_empty() {
        return;
    }
    let (dw, sw) = (dst.width as usize, src.width as usize);
    let len = area.width() as usize;
    let alpha = if src.format == PixelFormat::Xrgb32 { OPAQUE } else { 0 };
    for y in area.top..area.bottom {
        let d = &mut dst.data[y as usize * dw + area.left as usize..][..len];
        let s = &src.data[(y + dy) as usize * sw + (area.left + dx) as usize..][..len];
        if alpha == 0 {
            d.copy_from_slice(s);
        } else {
            for (d, s) in d.iter_mut().zip(s) {
                *d = s | alpha;
            }
        }
    }
}

/// Blit skipping pixels equal to the transparent colour key.
pub(crate) fn transparent(dst: &mut Pixmap, area: &Rect, bbox: &Rect, src: &Pixmap, src_area: &Rect, key: u32) {
    let s = Sampler { bbox: *bbox, src: *src_area };
    for_each(dst, area, bbox, None, |x, y, d| {
        if let Some(p) = sample(src, s.x(x), s.y(y))
            && p & RGB != key & RGB
        {
            *d = p | OPAQUE;
        }
    });
}

/// Premultiplied-alpha OVER with a global alpha factor.
pub(crate) fn alpha_blend(
    dst: &mut Pixmap,
    area: &Rect,
    bbox: &Rect,
    src: &Pixmap,
    src_area: &Rect,
    global_alpha: u8,
    src_has_alpha: bool,
) {
    let s = Sampler { bbox: *bbox, src: *src_area };
    let ga = u32::from(global_alpha);
    for_each(dst, area, bbox, None, |x, y, d| {
        let Some(p) = sample(src, s.x(x), s.y(y)) else { return };
        let p = if src_has_alpha { p } else { p | OPAQUE };
        *d = over(scale(p, ga), *d);
    });
}

/// Multiplies all four channels by `a / 255`.
#[inline]
pub(crate) fn scale(p: u32, a: u32) -> u32 {
    if a == 255 {
        return p;
    }
    let mul = |c: u32| ((c * a + 127) / 255) & 0xff;
    (mul(p >> 24) << 24) | (mul((p >> 16) & 0xff) << 16) | (mul((p >> 8) & 0xff) << 8) | mul(p & 0xff)
}

/// Premultiplied source-over: `src + dst * (1 - src.a)`.
#[inline]
pub(crate) fn over(src: u32, dst: u32) -> u32 {
    let inv = 255 - (src >> 24);
    let ch = |shift: u32| {
        let s = (src >> shift) & 0xff;
        let d = (dst >> shift) & 0xff;
        (s + (d * inv + 127) / 255).min(255) << shift
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

/// Ternary raster operation combining a brush, a source image and the destination.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_rop3(
    dst: &mut Pixmap,
    area: &Rect,
    bbox: &Rect,
    src: Option<(&Pixmap, &Rect)>,
    paint: Paint<'_>,
    code: u8,
    mask: Option<&Mask>,
) {
    let sampler = src.map(|(img, r)| (img, Sampler { bbox: *bbox, src: *r }));
    for_each(dst, area, bbox, mask, |x, y, d| {
        let s = sampler.map_or(0, |(img, s)| sample(img, s.x(x), s.y(y)).map_or(0, |p| opaque_if_xrgb(img, p)));
        *d = rop3(code, paint.at(x, y), s, *d);
    });
}

/// Copies a region of a surface onto itself (scrolling), handling overlap.
pub(crate) fn copy_bits(dst: &mut Pixmap, area: &Rect, bbox: &Rect, src_pos: Point) {
    let dx = src_pos.x - bbox.left;
    let dy = src_pos.y - bbox.top;
    let bounds = Rect::new(-dx, -dy, dst.width as i32 - dx, dst.height as i32 - dy);
    let area = area.intersect(&bounds);
    if area.is_empty() {
        return;
    }
    let w = dst.width as usize;
    let len = area.width() as usize;
    let mut copy_row = |y: i32| {
        let from = (y + dy) as usize * w + (area.left + dx) as usize;
        let to = y as usize * w + area.left as usize;
        dst.data.copy_within(from..from + len, to);
    };
    if dy > 0 {
        (area.top..area.bottom).for_each(&mut copy_row);
    } else {
        (area.top..area.bottom).rev().for_each(&mut copy_row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pix(w: u32, h: u32, data: Vec<u32>) -> Pixmap {
        Pixmap::from_data(w, h, PixelFormat::Xrgb32, data)
    }

    #[test]
    fn clip_rects_intersect_everything() {
        let bbox = Rect::new(-5, -5, 10, 10);
        let clip = Clip::Rects(vec![Rect::new(0, 0, 3, 3), Rect::new(20, 20, 30, 30)]);
        assert_eq!(clip_rects(&bbox, &clip, 8, 8), vec![Rect::new(0, 0, 3, 3)]);
        assert_eq!(clip_rects(&bbox, &Clip::None, 8, 8), vec![Rect::new(0, 0, 8, 8)]);
    }

    #[test]
    fn rop_ops() {
        assert_eq!(rop(ropd::OP_PUT, 0x123456, 0) & RGB, 0x123456);
        assert_eq!(rop(ropd::OP_XOR, 0xff00ff, 0x0f0f0f) & RGB, 0xf00ff0);
        assert_eq!(rop(ropd::OP_INVERS, 0, 0x00ff00) & RGB, 0xff00ff);
        assert_eq!(rop(ropd::OP_PUT | ropd::INVERS_SRC, 0, 0) & RGB, 0xffffff);
    }

    #[test]
    fn copy_respects_clip_and_offsets() {
        let src = pix(2, 2, vec![1, 2, 3, 4]);
        let mut dst = pix(3, 3, vec![0; 9]);
        let bbox = Rect::new(1, 1, 3, 3);
        copy(&mut dst, &Rect::new(1, 1, 3, 2), &bbox, &src, &Rect::new(0, 0, 2, 2), ropd::OP_PUT, None);
        let rgb: Vec<u32> = dst.data.iter().map(|p| p & RGB).collect();
        assert_eq!(rgb, vec![0, 0, 0, 0, 1, 2, 0, 0, 0]);
    }

    #[test]
    fn scaled_copy() {
        let src = pix(1, 1, vec![7]);
        let mut dst = pix(2, 2, vec![0; 4]);
        let bbox = Rect::new(0, 0, 2, 2);
        copy(&mut dst, &bbox, &bbox, &src, &Rect::new(0, 0, 1, 1), ropd::OP_PUT, None);
        assert!(dst.data.iter().all(|p| p & RGB == 7));
    }

    #[test]
    fn copy_bits_scroll_up_and_down() {
        let mut p = pix(1, 4, vec![1, 2, 3, 4]);
        // move rows 1..4 up to 0..3
        copy_bits(&mut p, &Rect::new(0, 0, 1, 3), &Rect::new(0, 0, 1, 3), Point { x: 0, y: 1 });
        assert_eq!(p.data, vec![2, 3, 4, 4]);
        let mut p = pix(1, 4, vec![1, 2, 3, 4]);
        // move rows 0..3 down to 1..4
        copy_bits(&mut p, &Rect::new(0, 1, 1, 4), &Rect::new(0, 1, 1, 4), Point { x: 0, y: 0 });
        assert_eq!(p.data, vec![1, 1, 2, 3]);
    }

    #[test]
    fn mask_limits_fill() {
        let mut dst = pix(2, 1, vec![0, 0]);
        let mask = Mask { width: 2, height: 1, bits: vec![true, false], pos: Point::default(), invert: false };
        let bbox = Rect::new(0, 0, 2, 1);
        fill(&mut dst, &bbox, &bbox, 0xabcdef, ropd::OP_PUT, Some(&mask));
        assert_eq!(dst.data[0] & RGB, 0xabcdef);
        assert_eq!(dst.data[1], 0);
    }

    #[test]
    fn alpha_over() {
        assert_eq!(over(0x8040_0000, 0xff00_00ff), 0xff40_007f);
        assert_eq!(scale(0xffff_ffff, 0), 0);
    }
}
