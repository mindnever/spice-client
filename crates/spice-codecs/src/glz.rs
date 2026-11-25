//! Global LZ ("GLZ") decoder (port of spice-gtk `decode-glz.c`).
//!
//! GLZ extends LZ with references into *previously decoded images*. The client
//! keeps a dictionary window of recent images ([`GlzWindow`]), shared by all
//! display channels of a session. The server tells us, with every image, how
//! far back the window must reach, which drives eviction.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::lz::{
    AlphaUnit, ByteReader, LZ_MAGIC, LZ_VERSION, LzType, Rgb16Unit, Rgb32Unit, Unit, copy_within, finish_rows,
};
use crate::pixmap::check_dims;
use crate::{CodecError, PixelFormat, Pixmap, Result};

const MAX_COPY: u32 = 32;

#[derive(Debug)]
struct GlzImage {
    /// The decoded image, shared with the caller (no second copy is kept).
    pixmap: Arc<Pixmap>,
    /// Whether stream order is top-down; otherwise stream row `r` is image
    /// row `height - 1 - r`.
    top_down: bool,
    /// Distance (in image ids) to the oldest image this one may still reference.
    win_head_dist: u32,
}

impl GlzImage {
    /// Calls `f` with consecutive runs of the pixels at stream positions
    /// `ofs..ofs + len` (references address images in stream order).
    fn stream_runs(&self, ofs: usize, len: usize, mut f: impl FnMut(&[u32])) -> Result<()> {
        let p = &*self.pixmap;
        let (w, h) = (p.width as usize, p.height as usize);
        let end = ofs.checked_add(len).filter(|&end| end <= w * h);
        let end = end.ok_or(CodecError::Corrupt("glz reference past image end"))?;
        if self.top_down {
            f(&p.data[ofs..end]);
            return Ok(());
        }
        let mut pos = ofs;
        while pos < end {
            let (row, col) = (pos / w, pos % w);
            let n = (w - col).min(end - pos);
            f(&p.data[(h - 1 - row) * w + col..][..n]);
            pos += n;
        }
        Ok(())
    }
}

/// The GLZ dictionary window: recently decoded images keyed by their GLZ id.
#[derive(Debug, Default)]
pub struct GlzWindow {
    images: BTreeMap<u64, GlzImage>,
    /// First id not yet received in a contiguous sequence.
    tail_gap: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct GlzHeader {
    ty: LzType,
    top_down: bool,
    width: u32,
    height: u32,
    row_pixels: usize,
    id: u64,
    win_head_dist: u32,
}

impl GlzHeader {
    fn read(r: &mut ByteReader<'_>) -> Result<Self> {
        let magic = r.u32()?;
        if magic != LZ_MAGIC {
            return Err(CodecError::BadMagic(magic));
        }
        let version = r.u32()?;
        if version != LZ_VERSION {
            return Err(CodecError::BadVersion(version));
        }
        let tmp = r.u8()?;
        let ty = LzType::from_u32(u32::from(tmp & 0x0f))?;
        let top_down = tmp >> 4 != 0;
        let width = r.u32()?;
        let height = r.u32()?;
        let stride = r.u32()?;
        check_dims(width, height)?;
        let row_pixels = if ty.is_palette() {
            let row = stride as usize * ty.pixels_per_unit();
            if row < width as usize || row > width as usize + 8 {
                return Err(CodecError::Corrupt("palette stride does not match width"));
            }
            // the padded rows are what gets allocated: bound them as well
            check_dims(row as u32, height)?;
            row
        } else {
            width as usize
        };
        let id = r.u64()?;
        if id == u64::MAX {
            // Ids count up from 0; reserving MAX keeps the window's `id + 1`
            // arithmetic overflow-free.
            return Err(CodecError::Corrupt("glz image id out of range"));
        }
        let win_head_dist = r.u32()?;
        Ok(Self { ty, top_down, width, height, row_pixels, id, win_head_dist })
    }
}

impl GlzWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops every image (used when the server resets the dictionary).
    pub fn clear(&mut self) {
        self.images.clear();
        self.tail_gap = None;
    }

    /// Number of images currently retained.
    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Decodes a `GLZ_RGB` image and adds it to the window.
    ///
    /// Returns [`CodecError::GlzMissingImage`] if the image references an image
    /// that has not arrived yet (possible with several display channels); the
    /// caller may retry once that image has been decoded. The window is left
    /// unchanged on error.
    pub fn decode(&mut self, data: &[u8]) -> Result<Arc<Pixmap>> {
        let mut r = ByteReader::new(data);
        let hdr = GlzHeader::read(&mut r)?;
        let mut pixels = vec![0u32; hdr.row_pixels * hdr.height as usize];

        let format = match hdr.ty {
            LzType::Rgb24 | LzType::Rgb32 => {
                self.decompress(&mut r, &Rgb32Unit, 1, hdr.id, &mut pixels)?;
                PixelFormat::Xrgb32
            }
            LzType::Rgba => {
                self.decompress(&mut r, &Rgb32Unit, 1, hdr.id, &mut pixels)?;
                self.decompress(&mut r, &AlphaUnit, 1, hdr.id, &mut pixels)?;
                PixelFormat::Argb32
            }
            LzType::Rgb16 => {
                self.decompress(&mut r, &Rgb16Unit, 1, hdr.id, &mut pixels)?;
                PixelFormat::Xrgb32
            }
            // Servers never send palette images through GLZ (the same bytes
            // would decode differently under different palettes), and no
            // palette is transmitted with GLZ data.
            LzType::Plt1Le | LzType::Plt1Be | LzType::Plt4Le | LzType::Plt4Be | LzType::Plt8 => {
                return Err(CodecError::MissingPalette);
            }
            LzType::Xxxa | LzType::A8 => return Err(CodecError::UnsupportedType(hdr.ty as u32)),
        };

        // GLZ images are never palette-based, so rows carry no padding.
        debug_assert_eq!(hdr.row_pixels, hdr.width as usize);
        let pixmap = Arc::new(finish_rows(pixels, hdr.row_pixels, hdr.width, hdr.height, hdr.top_down, format));
        let image = GlzImage { pixmap: pixmap.clone(), top_down: hdr.top_down, win_head_dist: hdr.win_head_dist };
        self.insert(hdr.id, image);
        Ok(pixmap)
    }

    fn insert(&mut self, id: u64, image: GlzImage) {
        self.images.insert(id, image);

        // Advance the contiguous tail, then release images no longer reachable
        // from the newest contiguous image (mirrors spice-gtk's logic).
        let first = *self.images.keys().next().expect("just inserted");
        let mut tail = self.tail_gap.map_or(first, |t| t.max(first));
        while self.images.contains_key(&tail) {
            tail += 1;
        }
        self.tail_gap = Some(tail);
        if let Some(newest) = tail.checked_sub(1).and_then(|t| self.images.get(&t)) {
            let oldest = (tail - 1).saturating_sub(u64::from(newest.win_head_dist));
            self.images = self.images.split_off(&oldest);
        }
    }

    fn decompress<U: Unit>(
        &self,
        r: &mut ByteReader<'_>,
        unit: &U,
        scale: usize,
        image_id: u64,
        out: &mut [u32],
    ) -> Result<()> {
        let limit = out.len();
        let mut op = 0usize;
        while op < limit {
            let ctrl = u32::from(r.u8()?);
            if ctrl >= MAX_COPY {
                let mut len = (ctrl >> 5) as usize;
                let mut pixel_flag = (ctrl >> 4) & 1 != 0;
                let mut pixel_ofs = ctrl & 0x0f;
                if len == 7 {
                    loop {
                        let code = r.u8()?;
                        // saturating: a hostile run of 0xff bytes must not overflow
                        len = len.saturating_add(usize::from(code));
                        if code != 255 {
                            break;
                        }
                    }
                }
                pixel_ofs += u32::from(r.u8()?) << 4;
                let code = u32::from(r.u8()?);
                let image_flag = (code >> 6) & 0x03;
                let mut image_dist: u64;
                if !pixel_flag {
                    image_dist = u64::from(code & 0x3f);
                    for i in 0..image_flag {
                        image_dist += u64::from(r.u8()?) << (6 + 8 * i);
                    }
                } else {
                    pixel_flag = (code >> 5) & 1 != 0;
                    pixel_ofs += (code & 0x1f) << 12;
                    image_dist = 0;
                    for i in 0..image_flag {
                        image_dist += u64::from(r.u8()?) << (8 * i);
                    }
                    if pixel_flag {
                        pixel_ofs += u32::from(r.u8()?) << 17;
                    }
                }
                let len = len.saturating_add(U::MATCH_BIAS as usize).saturating_mul(scale);
                if image_dist == 0 {
                    pixel_ofs += 1;
                }
                let ofs = pixel_ofs as usize * scale;
                if len > limit - op {
                    return Err(CodecError::Corrupt("glz reference overflows image"));
                }
                if image_dist == 0 {
                    if ofs > op {
                        return Err(CodecError::Corrupt("glz reference before image start"));
                    }
                    copy_within::<U>(out, op - ofs, op, len);
                } else {
                    let ref_id = image_id.checked_sub(image_dist).ok_or(CodecError::Corrupt("glz image distance"))?;
                    let src = self.images.get(&ref_id).ok_or(CodecError::GlzMissingImage(ref_id))?;
                    let mut dst = out[op..op + len].iter_mut();
                    src.stream_runs(ofs, len, |run| {
                        // `run` first: zip must not pull a destination pixel it won't fill.
                        for (s, d) in run.iter().zip(dst.by_ref()) {
                            *d = U::merge(*s, *d);
                        }
                    })?;
                }
                op += len;
            } else {
                let count = (ctrl + 1) as usize;
                if op + count * scale > limit {
                    return Err(CodecError::Corrupt("glz literal run overflows image"));
                }
                for _ in 0..count {
                    unit.literal(r, &mut out[op..op + scale])?;
                    op += scale;
                }
            }
        }
        Ok(())
    }
}

/// Decodes a `ZLIB_GLZ_RGB` image: zlib-inflate to `glz_size` bytes, then GLZ.
pub fn decode_zlib_glz(window: &mut GlzWindow, glz_size: u32, data: &[u8]) -> Result<Arc<Pixmap>> {
    let glz = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, glz_size as usize)
        .map_err(|_| CodecError::Corrupt("zlib inflate failed"))?;
    window.decode(&glz)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(ty: u8, top_down: bool, w: u32, h: u32, id: u64, dist: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&LZ_MAGIC.to_be_bytes());
        v.extend_from_slice(&LZ_VERSION.to_be_bytes());
        v.push(ty | (u8::from(top_down) << 4));
        for x in [w, h, w * 4] {
            v.extend_from_slice(&x.to_be_bytes());
        }
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(&dist.to_be_bytes());
        v
    }

    #[test]
    fn cross_image_reference() {
        let mut win = GlzWindow::new();
        // image 0: four literal pixels
        let mut a = header(8, true, 4, 1, 0, 0);
        a.push(3);
        for i in 1..=4u8 {
            a.extend_from_slice(&[i, 0, 0]);
        }
        let img_a = win.decode(&a).unwrap();
        assert_eq!(img_a.data, vec![1, 2, 3, 4]);

        // image 1: copy 4 pixels from image 0 at pixel offset 0.
        // ctrl: len=4 (no ext), pixel_flag=0, pixel_ofs low nibble=0
        // next byte: pixel_ofs += b<<4 (0); next: image_flag=0, image_dist=1
        let mut b = header(8, true, 4, 1, 1, 1);
        b.extend_from_slice(&[4 << 5, 0, 1]);
        let img_b = win.decode(&b).unwrap();
        assert_eq!(img_b.data, vec![1, 2, 3, 4]);
        assert_eq!(win.len(), 2);

        // image 2 with win_head_dist 0 evicts everything older
        let mut c = header(8, true, 1, 1, 2, 0);
        c.extend_from_slice(&[0, 9, 9, 9]);
        win.decode(&c).unwrap();
        assert_eq!(win.len(), 1);
    }

    #[test]
    fn cross_reference_into_bottom_up_image() {
        let mut win = GlzWindow::new();
        // image 0: 2x2 bottom-up; stream order is rows [1,2] then [3,4]
        let mut a = header(8, false, 2, 2, 0, 0);
        a.push(3);
        for i in 1..=4u8 {
            a.extend_from_slice(&[i, 0, 0]);
        }
        let img_a = win.decode(&a).unwrap();
        assert_eq!(img_a.data, vec![3, 4, 1, 2], "stored top-down");
        // image 1: 3x1 copying stream pixels 1..4 of image 0 (crosses a row)
        let mut b = header(8, true, 3, 1, 1, 1);
        b.extend_from_slice(&[(3 << 5) | 1, 0, 1]);
        assert_eq!(win.decode(&b).unwrap().data, vec![2, 3, 4]);
    }

    #[test]
    fn missing_reference_leaves_window_untouched() {
        let mut win = GlzWindow::new();
        let mut b = header(8, true, 4, 1, 5, 1);
        b.extend_from_slice(&[4 << 5, 0, 1]);
        assert!(matches!(win.decode(&b), Err(CodecError::GlzMissingImage(4))));
        assert!(win.is_empty());
    }

    #[test]
    fn hostile_ids_and_lengths_do_not_panic() {
        // largest possible image id
        let mut win = GlzWindow::new();
        let mut a = header(8, true, 1, 1, u64::MAX, 0);
        a.extend_from_slice(&[0, 1, 2, 3]);
        let _ = win.decode(&a);
        let mut b = header(8, true, 1, 1, u64::MAX - 1, 0);
        b.extend_from_slice(&[0, 1, 2, 3]);
        let _ = win.decode(&b);

        // a length extension long enough to overflow a u32 length,
        // referencing a previous image
        let mut win = GlzWindow::new();
        let mut c = header(8, true, 4, 1, 0, 0);
        c.extend_from_slice(&[3, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0, 0]);
        win.decode(&c).unwrap();
        let mut d = header(8, true, 4, 1, 1, 1);
        d.push(7 << 5);
        d.resize(d.len() + (u32::MAX / 255) as usize + 2, 0xff);
        d.extend_from_slice(&[0, 0, 1]);
        assert!(win.decode(&d).is_err());
        assert_eq!(win.len(), 1);
    }
}
