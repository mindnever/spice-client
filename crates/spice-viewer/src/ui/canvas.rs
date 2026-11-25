//! Pixel buffer drawing and text rendering (fontdue, bundled Ubuntu font).

use std::collections::HashMap;

/// A rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// A `0RGB` frame buffer to draw on.
#[derive(Debug)]
pub struct Canvas<'a> {
    buf: &'a mut [u32],
    width: u32,
    height: u32,
}

impl<'a> Canvas<'a> {
    pub fn new(buf: &'a mut [u32], width: u32, height: u32) -> Self {
        assert_eq!(buf.len(), width as usize * height as usize);
        Self { buf, width, height }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fill(&mut self, color: u32) {
        self.buf.fill(color);
    }

    /// Fills a rectangle (snapped to whole pixels).
    pub fn fill_rect(&mut self, r: Rect, color: u32) {
        let x0 = r.x.round().clamp(0.0, self.width as f32) as usize;
        let x1 = (r.x + r.w).round().clamp(0.0, self.width as f32) as usize;
        let y0 = r.y.round().clamp(0.0, self.height as f32) as usize;
        let y1 = (r.y + r.h).round().clamp(0.0, self.height as f32) as usize;
        for y in y0..y1 {
            self.buf[y * self.width as usize..][x0..x1].fill(color);
        }
    }

    /// A rectangle with a `t`-pixel border.
    pub fn frame(&mut self, r: Rect, t: f32, fill: u32, border: u32) {
        self.fill_rect(r, border);
        self.fill_rect(Rect::new(r.x + t, r.y + t, r.w - 2.0 * t, r.h - 2.0 * t), fill);
    }

    /// Blends `color` into one pixel with coverage `alpha` (0..=255).
    pub fn blend(&mut self, x: i32, y: i32, color: u32, alpha: u8) {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height || alpha == 0 {
            return;
        }
        let p = &mut self.buf[y as usize * self.width as usize + x as usize];
        let a = u32::from(alpha);
        let mix = |shift: u32| ((((color >> shift) & 0xff) * a + ((*p >> shift) & 0xff) * (255 - a)) / 255) << shift;
        *p = mix(16) | mix(8) | mix(0);
    }

    /// Draws a straight line `t` pixels thick (for the checkbox tick).
    pub fn line(&mut self, (x0, y0): (f32, f32), (x1, y1): (f32, f32), t: f32, color: u32) {
        let steps = ((x1 - x0).abs().max((y1 - y0).abs()) * 2.0).ceil().max(1.0) as usize;
        for i in 0..=steps {
            let f = i as f32 / steps as f32;
            let (x, y) = (x0 + (x1 - x0) * f, y0 + (y1 - y0) * f);
            self.fill_rect(Rect::new(x - t / 2.0, y - t / 2.0, t, t), color);
        }
    }
}

/// Rasterises and caches glyphs.
pub struct Text {
    font: fontdue::Font,
    cache: HashMap<(char, u32), (fontdue::Metrics, Vec<u8>)>,
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Text").field("cached_glyphs", &self.cache.len()).finish_non_exhaustive()
    }
}

impl Text {
    pub fn new() -> Self {
        let font = fontdue::Font::from_bytes(epaint_default_fonts::UBUNTU_LIGHT, fontdue::FontSettings::default())
            .expect("bundled font is valid");
        Self { font, cache: HashMap::new() }
    }

    /// Whether the font has a glyph for `c`.
    pub fn has_glyph(&self, c: char) -> bool {
        self.font.lookup_glyph_index(c) != 0
    }

    fn glyph(&mut self, c: char, size: f32) -> &(fontdue::Metrics, Vec<u8>) {
        let key = (c, (size * 4.0).round() as u32);
        self.cache.entry(key).or_insert_with(|| self.font.rasterize(c, size))
    }

    pub fn width(&mut self, s: &str, size: f32) -> f32 {
        s.chars().map(|c| self.glyph(c, size).0.advance_width).sum()
    }

    /// Draws `s` with its baseline at `y`, starting at `x`. Returns the end x.
    pub fn draw(&mut self, canvas: &mut Canvas<'_>, x: f32, y: f32, s: &str, size: f32, color: u32) -> f32 {
        let mut pen = x;
        for c in s.chars() {
            let (m, bitmap) = self.glyph(c, size);
            let gx = (pen + m.xmin as f32).round() as i32;
            let gy = (y - m.ymin as f32 - m.height as f32).round() as i32;
            for row in 0..m.height {
                for col in 0..m.width {
                    canvas.blend(gx + col as i32, gy + row as i32, color, bitmap[row * m.width + col]);
                }
            }
            pen += m.advance_width;
        }
        pen
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}
