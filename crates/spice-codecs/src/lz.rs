//! SPICE LZ decoder (port of spice-common `lz.c` / `lz_decompress_tmpl.c`).
//!
//! The compressed stream is a sequence of control bytes, each introducing either
//! a run of literal "units" or a back-reference `(distance, length)` into the
//! already-decoded output. A unit is one pixel for RGB formats and one byte for
//! palette formats (which expands to 1, 2 or 8 output pixels).

use crate::pixmap::{check_dims, rgb555_to_xrgb};
use crate::{CodecError, PixelFormat, Pixmap, Result};

pub(crate) const LZ_MAGIC: u32 = 0x2020_5a4c; // "LZ  "
pub(crate) const LZ_VERSION: u32 = 0x0001_0001;

const MAX_COPY: u32 = 32;
const MAX_DISTANCE: u32 = 8191;

/// A SPICE palette: entries are `0x00RRGGBB`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub unique: u64,
    pub entries: Vec<u32>,
}

/// The `LzImageType` enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LzType {
    Plt1Le = 1,
    Plt1Be,
    Plt4Le,
    Plt4Be,
    Plt8,
    Rgb16,
    Rgb24,
    Rgb32,
    Rgba,
    Xxxa,
    A8,
}

impl LzType {
    pub(crate) fn from_u32(v: u32) -> Result<Self> {
        Ok(match v {
            1 => Self::Plt1Le,
            2 => Self::Plt1Be,
            3 => Self::Plt4Le,
            4 => Self::Plt4Be,
            5 => Self::Plt8,
            6 => Self::Rgb16,
            7 => Self::Rgb24,
            8 => Self::Rgb32,
            9 => Self::Rgba,
            10 => Self::Xxxa,
            11 => Self::A8,
            _ => return Err(CodecError::UnsupportedType(v)),
        })
    }

    /// Output pixels produced by one compressed unit (byte) for palette types.
    pub(crate) fn pixels_per_unit(self) -> usize {
        match self {
            Self::Plt1Le | Self::Plt1Be => 8,
            Self::Plt4Le | Self::Plt4Be => 2,
            _ => 1,
        }
    }

    pub(crate) fn is_palette(self) -> bool {
        matches!(self, Self::Plt1Le | Self::Plt1Be | Self::Plt4Le | Self::Plt4Be | Self::Plt8)
    }
}

/// Big-endian byte reader over the compressed stream.
#[derive(Debug)]
pub(crate) struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    pub(crate) fn u8(&mut self) -> Result<u8> {
        let b = *self.data.get(self.pos).ok_or(CodecError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        let bytes = self.data.get(self.pos..self.pos + 4).ok_or(CodecError::Truncated)?;
        self.pos += 4;
        Ok(u32::from_be_bytes(bytes.try_into().expect("4 bytes")))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok((u64::from(self.u32()?) << 32) | u64::from(self.u32()?))
    }
}

// ---------------------------------------------------------------------------
// Pixel sinks: how literals are expanded and how references copy pixels.
// ---------------------------------------------------------------------------

/// Describes how one LZ "unit" maps to output pixels.
pub(crate) trait Unit {
    /// Minimum match length (in units) that the encoder biases lengths by.
    /// Includes the `len--` performed by the plain LZ decoder.
    const MATCH_BIAS: u32;
    /// Writes the pixels for one literal unit at `out[at..at + scale]`.
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()>;
    /// Combines a referenced pixel into an existing output pixel.
    fn merge(src: u32, _dst: u32) -> u32 {
        src
    }
}

pub(crate) struct Rgb32Unit;
impl Unit for Rgb32Unit {
    const MATCH_BIAS: u32 = 0;
    #[inline]
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()> {
        let b = u32::from(r.u8()?);
        let g = u32::from(r.u8()?);
        let rr = u32::from(r.u8()?);
        out[0] = (rr << 16) | (g << 8) | b;
        Ok(())
    }
}

pub(crate) struct Rgb16Unit;
impl Unit for Rgb16Unit {
    const MATCH_BIAS: u32 = 1;
    #[inline]
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()> {
        let hi = u16::from(r.u8()?);
        let lo = u16::from(r.u8()?);
        out[0] = rgb555_to_xrgb((hi << 8) | lo);
        Ok(())
    }
}

/// Writes only the alpha byte (`XXXA` / second pass of `RGBA`).
pub(crate) struct AlphaUnit;
impl Unit for AlphaUnit {
    const MATCH_BIAS: u32 = 2;
    #[inline]
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()> {
        out[0] = (out[0] & 0x00ff_ffff) | (u32::from(r.u8()?) << 24);
        Ok(())
    }
    #[inline]
    fn merge(src: u32, dst: u32) -> u32 {
        (dst & 0x00ff_ffff) | (src & 0xff00_0000)
    }
}

/// `A8` expanded to a pixel with zero colour and the given alpha.
struct A8Unit;
impl Unit for A8Unit {
    const MATCH_BIAS: u32 = 2;
    #[inline]
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()> {
        out[0] = u32::from(r.u8()?) << 24;
        Ok(())
    }
}

/// Palette byte expanded to 1, 2 or 8 pixels.
pub(crate) struct PaletteUnit<'p> {
    pub(crate) ty: LzType,
    pub(crate) entries: &'p [u32],
}

impl Unit for PaletteUnit<'_> {
    const MATCH_BIAS: u32 = 2;
    #[inline]
    fn literal(&self, r: &mut ByteReader<'_>, out: &mut [u32]) -> Result<()> {
        let byte = r.u8()?;
        let ents = self.entries;
        let n = ents.len();
        let ent = |i: usize| ents[i % n] & 0x00ff_ffff;
        match self.ty {
            LzType::Plt8 => out[0] = ent(usize::from(byte)),
            LzType::Plt4Be => {
                out[0] = ent(usize::from(byte >> 4));
                out[1] = ent(usize::from(byte & 0x0f));
            }
            LzType::Plt4Le => {
                out[0] = ent(usize::from(byte & 0x0f));
                out[1] = ent(usize::from(byte >> 4));
            }
            LzType::Plt1Be => {
                for (i, px) in out[..8].iter_mut().enumerate() {
                    *px = ent(usize::from((byte >> (7 - i)) & 1));
                }
            }
            LzType::Plt1Le => {
                for (i, px) in out[..8].iter_mut().enumerate() {
                    *px = ent(usize::from((byte >> i) & 1));
                }
            }
            _ => unreachable!("PaletteUnit used with non-palette type"),
        }
        Ok(())
    }
}

/// Copies `len` pixels from `src` to `dst` within `out`, forward, element by
/// element (overlapping runs replicate, exactly like the C implementation).
#[inline]
pub(crate) fn copy_within<U: Unit>(out: &mut [u32], src: usize, dst: usize, len: usize) {
    if dst - src >= len {
        let (head, tail) = out.split_at_mut(dst);
        for (d, s) in tail[..len].iter_mut().zip(&head[src..src + len]) {
            *d = U::merge(*s, *d);
        }
    } else {
        for i in 0..len {
            out[dst + i] = U::merge(out[src + i], out[dst + i]);
        }
    }
}

/// The plain (non-global) LZ decompression loop. Fills `out` completely.
/// `scale` is the number of output pixels per compressed unit.
fn decompress<U: Unit>(r: &mut ByteReader<'_>, unit: &U, scale: usize, out: &mut [u32]) -> Result<()> {
    let limit = out.len();
    let mut op = 0usize;
    while op < limit {
        let ctrl = u32::from(r.u8()?);
        if ctrl >= MAX_COPY {
            let mut len = ((ctrl >> 5) - 1) as usize;
            let mut ofs = (ctrl & 31) << 8;
            if len == 6 {
                loop {
                    let code = r.u8()?;
                    // saturating: a hostile run of 0xff bytes must not overflow
                    len = len.saturating_add(usize::from(code));
                    if code != 255 {
                        break;
                    }
                }
            }
            let code = u32::from(r.u8()?);
            ofs += code;
            if code == 255 && ofs - code == 31 << 8 {
                ofs = (u32::from(r.u8()?) << 8) + u32::from(r.u8()?) + MAX_DISTANCE;
            }
            let len = len.saturating_add(1 + U::MATCH_BIAS as usize).saturating_mul(scale);
            let ofs = (ofs + 1) as usize * scale;
            if ofs > op || len > limit - op {
                return Err(CodecError::Corrupt("lz reference out of bounds"));
            }
            copy_within::<U>(out, op - ofs, op, len);
            op += len;
        } else {
            let count = (ctrl + 1) as usize;
            if op + count * scale > limit {
                return Err(CodecError::Corrupt("lz literal run overflows image"));
            }
            for _ in 0..count {
                unit.literal(r, &mut out[op..op + scale])?;
                op += scale;
            }
        }
    }
    Ok(())
}

/// Parsed LZ stream header.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LzHeader {
    pub(crate) ty: LzType,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: u32,
    pub(crate) top_down: bool,
}

impl LzHeader {
    fn read(r: &mut ByteReader<'_>) -> Result<Self> {
        let magic = r.u32()?;
        if magic != LZ_MAGIC {
            return Err(CodecError::BadMagic(magic));
        }
        let version = r.u32()?;
        if version != LZ_VERSION {
            return Err(CodecError::BadVersion(version));
        }
        let ty = LzType::from_u32(r.u32()?)?;
        let width = r.u32()?;
        let height = r.u32()?;
        let stride = r.u32()?;
        let top_down = r.u32()? != 0;
        check_dims(width, height)?;
        Ok(Self { ty, width, height, stride, top_down })
    }

    /// Width in pixels of a decoded row (palette rows may include padding pixels).
    pub(crate) fn row_pixels(&self) -> Result<usize> {
        if self.ty.is_palette() {
            let row = self.stride as usize * self.ty.pixels_per_unit();
            if row < self.width as usize || row > self.width as usize + 8 {
                return Err(CodecError::Corrupt("palette stride does not match width"));
            }
            // the padded rows are what gets allocated: bound them as well
            check_dims(row as u32, self.height)?;
            Ok(row)
        } else {
            Ok(self.width as usize)
        }
    }
}

/// Crops padded rows down to `width` and converts stream order to top-down.
pub(crate) fn finish_rows(
    linear: Vec<u32>,
    row_pixels: usize,
    width: u32,
    height: u32,
    top_down: bool,
    format: PixelFormat,
) -> Pixmap {
    let data = if row_pixels == width as usize {
        linear
    } else {
        linear.chunks_exact(row_pixels).flat_map(|row| &row[..width as usize]).copied().collect()
    };
    let mut pixmap = Pixmap::from_data(width, height, format, data);
    if !top_down {
        pixmap.flip_vertical();
    }
    pixmap
}

/// Decodes an `LZ_RGB` or `LZ_PLT` image. `palette` is required for palette types.
pub fn decode_lz(data: &[u8], palette: Option<&Palette>) -> Result<Pixmap> {
    let mut r = ByteReader::new(data);
    let hdr = LzHeader::read(&mut r)?;
    let row = hdr.row_pixels()?;
    let mut out = vec![0u32; row * hdr.height as usize];

    let format = match hdr.ty {
        LzType::Rgb24 | LzType::Rgb32 => {
            decompress(&mut r, &Rgb32Unit, 1, &mut out)?;
            PixelFormat::Xrgb32
        }
        LzType::Rgba => {
            decompress(&mut r, &Rgb32Unit, 1, &mut out)?;
            decompress(&mut r, &AlphaUnit, 1, &mut out)?;
            PixelFormat::Argb32
        }
        LzType::Rgb16 => {
            decompress(&mut r, &Rgb16Unit, 1, &mut out)?;
            PixelFormat::Xrgb32
        }
        LzType::Xxxa => {
            decompress(&mut r, &AlphaUnit, 1, &mut out)?;
            PixelFormat::Argb32
        }
        LzType::A8 => {
            decompress(&mut r, &A8Unit, 1, &mut out)?;
            PixelFormat::Argb32
        }
        ty => {
            let palette = palette.filter(|p| !p.entries.is_empty()).ok_or(CodecError::MissingPalette)?;
            let unit = PaletteUnit { ty, entries: &palette.entries };
            decompress(&mut r, &unit, ty.pixels_per_unit(), &mut out)?;
            PixelFormat::Xrgb32
        }
    };
    Ok(finish_rows(out, row, hdr.width, hdr.height, hdr.top_down, format))
}

/// Decodes an `XXXA` alpha plane and stores it into the alpha byte of `target`.
/// Used by `JPEG_ALPHA` images. `top_down` is the orientation flag sent with the image.
pub(crate) fn decode_alpha_into(data: &[u8], target: &mut Pixmap, top_down: bool) -> Result<()> {
    let mut r = ByteReader::new(data);
    let hdr = LzHeader::read(&mut r)?;
    if hdr.ty != LzType::Xxxa || hdr.width != target.width || hdr.height != target.height {
        return Err(CodecError::Corrupt("alpha plane does not match image"));
    }
    if hdr.top_down != top_down {
        return Err(CodecError::Corrupt("alpha plane orientation mismatch"));
    }
    if !top_down {
        target.flip_vertical();
    }
    decompress(&mut r, &AlphaUnit, 1, &mut target.data)?;
    if !top_down {
        target.flip_vertical();
    }
    target.format = PixelFormat::Argb32;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal LZ stream builder producing only literal runs (valid encoder output).
    pub(crate) fn encode_literals(
        ty: u32,
        width: u32,
        height: u32,
        stride: u32,
        top_down: bool,
        units: &[&[u8]],
    ) -> Vec<u8> {
        let mut v = Vec::new();
        for w in [LZ_MAGIC, LZ_VERSION, ty, width, height, stride, u32::from(top_down)] {
            v.extend_from_slice(&w.to_be_bytes());
        }
        for chunk in units.chunks(32) {
            v.push(chunk.len() as u8 - 1);
            for u in chunk {
                v.extend_from_slice(u);
            }
        }
        v
    }

    #[test]
    fn rgb32_literals_bottom_up() {
        let px: Vec<[u8; 3]> = (0..6u8).map(|i| [i, i + 10, i + 20]).collect();
        let units: Vec<&[u8]> = px.iter().map(|p| &p[..]).collect();
        let data = encode_literals(8, 3, 2, 12, false, &units);
        let img = decode_lz(&data, None).unwrap();
        // bottom-up: first stream row is the last image row
        assert_eq!(img.row(1), &[0x140a00, 0x150b01, 0x160c02]);
        assert_eq!(img.row(0), &[0x170d03, 0x180e04, 0x190f05]);
    }

    #[test]
    fn rgb32_run_reference() {
        // one literal pixel, then a run reference of length 7 at distance 1
        let mut data = encode_literals(8, 8, 1, 32, true, &[&[1, 2, 3]]);
        // ctrl: len field = 7 (=> extended), ofs high = 0; ext len byte = 0; ofs byte = 0
        // decoded len = (7-1) + 0 + 1 = 7, ofs = 0 + 1 = 1
        data.extend_from_slice(&[7 << 5, 0, 0]);
        let img = decode_lz(&data, None).unwrap();
        assert!(img.data.iter().all(|&p| p == 0x030201));
    }

    #[test]
    fn plt1_be_with_padding() {
        // width 10, stride 2 bytes => 16 pixels per row, cropped to 10
        let pal = Palette { unique: 1, entries: vec![0x000000, 0xffffff] };
        let data = encode_literals(2, 10, 1, 2, true, &[&[0b1010_0000], &[0b1100_0000]]);
        let img = decode_lz(&data, Some(&pal)).unwrap();
        let w = 0xffffff;
        assert_eq!(img.data, vec![w, 0, w, 0, 0, 0, 0, 0, w, w]);
    }

    #[test]
    fn rgb16_literal() {
        let data = encode_literals(6, 1, 1, 2, true, &[&[0x7c, 0x00]]);
        assert_eq!(decode_lz(&data, None).unwrap().data, vec![0xff0000]);
    }

    #[test]
    fn rgba_two_passes() {
        let mut data = encode_literals(9, 2, 1, 8, true, &[&[1, 2, 3], &[4, 5, 6]]);
        // alpha pass: two literal alpha bytes
        data.extend_from_slice(&[1, 0x80, 0xff]);
        let img = decode_lz(&data, None).unwrap();
        assert_eq!(img.data, vec![0x8003_0201, 0xff06_0504]);
        assert_eq!(img.format, PixelFormat::Argb32);
    }

    #[test]
    fn rejects_truncated_and_bad_refs() {
        let data = encode_literals(8, 4, 4, 16, true, &[&[1, 2, 3]]);
        assert!(decode_lz(&data, None).is_err());
        for cut in 0..data.len() {
            assert!(decode_lz(&data[..cut], None).is_err());
        }
        // reference before start of image
        let mut bad = encode_literals(8, 4, 1, 16, true, &[]);
        bad.extend_from_slice(&[0x20 | 1, 5]);
        assert!(decode_lz(&bad, None).is_err());
    }

    #[test]
    fn huge_match_length_is_rejected() {
        // A length extension of ~17M 0xff bytes would overflow a u32 length.
        let mut data = encode_literals(8, 4, 1, 16, true, &[&[1, 2, 3]]);
        data.push(7 << 5);
        data.resize(data.len() + (u32::MAX / 255) as usize + 2, 0xff);
        data.extend_from_slice(&[0, 0]);
        assert!(decode_lz(&data, None).is_err());
    }
}
