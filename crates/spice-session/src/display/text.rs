//! Rasterised glyph strings for `DRAW_TEXT`.

use spice_codecs::Pixmap;
use spice_proto::msg::display::{GlyphString, Rect, string_flags};

use super::canvas::{Paint, fetch, over, scale, store};

/// Coverage (0–255) of a glyph string over `rect`.
#[derive(Debug)]
pub(crate) struct Coverage {
    pub rect: Rect,
    pub data: Vec<u8>,
}

impl Coverage {
    /// Merges the glyphs of `string`, keeping only the part inside `limit`.
    /// Overlapping glyphs keep the higher coverage. Like the reference
    /// client, 4-bit coverage `n` becomes `n << 4`.
    pub(crate) fn new(string: &GlyphString<'_>, limit: &Rect) -> Option<Self> {
        let boxes: Vec<Rect> = string.glyphs.iter().filter_map(glyph_box).collect();
        let bounds = boxes.iter().fold(Rect::default(), |acc, r| acc.union(r));
        let rect = bounds.intersect(limit);
        if rect.is_empty() {
            return None;
        }
        let width = rect.width() as usize;
        let mut data = vec![0u8; width * rect.height() as usize];
        let bpp = usize::from(string.bpp);
        let top_down = string.flags & string_flags::RASTER_TOP_DOWN != 0;
        for (glyph, b) in string.glyphs.iter().zip(&boxes) {
            let area = b.intersect(&rect);
            if area.is_empty() {
                continue;
            }
            let (w, h) = (usize::from(glyph.width), usize::from(glyph.height));
            let stride = (bpp * w).div_ceil(8);
            for y in area.top..area.bottom {
                let gy = (y - b.top) as usize;
                let row = &glyph.data[if top_down { gy } else { h - 1 - gy } * stride..][..stride];
                let out = &mut data[(y - rect.top) as usize * width..][..width];
                for x in area.left..area.right {
                    let gx = (x - b.left) as usize;
                    let v = match bpp {
                        1 => (row[gx / 8] >> (7 - gx % 8) & 1) * 0xff,
                        4 => (row[gx / 2] << (4 * (gx % 2))) & 0xf0,
                        _ => row[gx],
                    };
                    let o = &mut out[(x - rect.left) as usize];
                    *o = (*o).max(v);
                }
            }
        }
        Some(Self { rect, data })
    }
}

/// The surface rectangle a glyph covers, or `None` if it is empty or out of range.
fn glyph_box(g: &spice_proto::msg::display::Glyph<'_>) -> Option<Rect> {
    let left = g.render_pos.x.checked_add(g.glyph_origin.x)?;
    let top = g.render_pos.y.checked_add(g.glyph_origin.y)?;
    let r = Rect::new(left, top, left.checked_add(g.width.into())?, top.checked_add(g.height.into())?);
    (!r.is_empty()).then_some(r)
}

/// Draws `paint` through the glyph coverage onto `area` (source-over).
pub(crate) fn draw(dst: &mut Pixmap, area: &Rect, coverage: &Coverage, paint: Paint<'_>) {
    let r = area.intersect(&coverage.rect);
    if r.is_empty() {
        return;
    }
    let (w, cw) = (dst.width as usize, coverage.rect.width() as usize);
    let format = dst.format;
    for y in r.top..r.bottom {
        let cov = &coverage.data[(y - coverage.rect.top) as usize * cw..][..cw];
        let row = &mut dst.data[y as usize * w..][..w];
        for x in r.left..r.right {
            let c = cov[(x - coverage.rect.left) as usize];
            if c != 0 {
                let d = &mut row[x as usize];
                *d = store(format, over(scale(paint.at(x, y), u32::from(c)), fetch(format, *d)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use spice_codecs::PixelFormat;
    use spice_proto::msg::display::{Glyph, Point};

    use super::*;

    fn glyph(x: i32, y: i32, width: u16, height: u16, data: &[u8]) -> Glyph<'_> {
        Glyph { render_pos: Point { x, y }, glyph_origin: Point { x: 0, y: -i32::from(height) }, width, height, data }
    }

    #[test]
    fn one_bit_glyphs_are_bottom_up_msb_first() {
        // 3x2 glyph: bottom row 100, top row 011.
        let data = [0b1000_0000, 0b0110_0000];
        let s = GlyphString { flags: string_flags::RASTER_A1, bpp: 1, glyphs: vec![glyph(1, 2, 3, 2, &data)] };
        let cov = Coverage::new(&s, &Rect::new(0, 0, 10, 10)).unwrap();
        assert_eq!(cov.rect, Rect::new(1, 0, 4, 2));
        assert_eq!(cov.data, vec![0, 255, 255, 255, 0, 0]);
    }

    #[test]
    fn four_bit_glyphs_and_overlap() {
        let a = [0xf8u8];
        let b = [0x4cu8];
        let s = GlyphString {
            flags: string_flags::RASTER_A4 | string_flags::RASTER_TOP_DOWN,
            bpp: 4,
            glyphs: vec![glyph(0, 1, 2, 1, &a), glyph(1, 1, 2, 1, &b)],
        };
        let cov = Coverage::new(&s, &Rect::new(0, 0, 10, 10)).unwrap();
        assert_eq!(cov.data, vec![0xf0, 0x80, 0xc0]);
    }

    #[test]
    fn coverage_is_limited_to_the_drawing_area() {
        let data = [0xff; 32];
        let far = glyph(i32::MAX - 10, 4, 8, 4, &data);
        let near = glyph(2, 4, 8, 4, &data);
        let s = GlyphString { flags: string_flags::RASTER_A8, bpp: 8, glyphs: vec![near, far] };
        let cov = Coverage::new(&s, &Rect::new(0, 0, 4, 4)).unwrap();
        assert_eq!(cov.rect, Rect::new(2, 0, 4, 4));
    }

    #[test]
    fn text_is_drawn_over_the_destination() {
        let data = [0x80u8, 0xff];
        let s = GlyphString { flags: string_flags::RASTER_A8, bpp: 8, glyphs: vec![glyph(0, 1, 2, 1, &data)] };
        let cov = Coverage::new(&s, &Rect::new(0, 0, 3, 1)).unwrap();
        let mut dst = Pixmap::from_data(3, 1, PixelFormat::Xrgb32, vec![0xff00_00ff; 3]);
        draw(&mut dst, &Rect::new(0, 0, 3, 1), &cov, Paint::Solid(0xffff_0000));
        assert_eq!(dst.data, vec![0xff80_007f, 0xffff_0000, 0xff00_00ff]);
    }
}
