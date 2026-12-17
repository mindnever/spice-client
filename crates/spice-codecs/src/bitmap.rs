//! Uncompressed SPICE bitmaps (`SPICE_IMAGE_TYPE_BITMAP`).

use crate::pixmap::{check_dims, rgb555_to_xrgb};
use crate::{CodecError, Palette, PixelFormat, Pixmap, Result};

/// The SPICE `bitmap_fmt` enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitmapFormat {
    Bit1Le = 1,
    Bit1Be,
    Bit4Le,
    Bit4Be,
    Bit8,
    Rgb16,
    Rgb24,
    Rgb32,
    Rgba,
    A8,
}

impl BitmapFormat {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Self::Bit1Le,
            2 => Self::Bit1Be,
            3 => Self::Bit4Le,
            4 => Self::Bit4Be,
            5 => Self::Bit8,
            6 => Self::Rgb16,
            7 => Self::Rgb24,
            8 => Self::Rgb32,
            9 => Self::Rgba,
            10 => Self::A8,
            _ => return Err(CodecError::UnsupportedType(u32::from(v))),
        })
    }

    /// Minimum number of bytes needed for a row of `width` pixels.
    pub fn row_bytes(self, width: u32) -> usize {
        let w = width as usize;
        match self {
            Self::Bit1Le | Self::Bit1Be => w.div_ceil(8),
            Self::Bit4Le | Self::Bit4Be => w.div_ceil(2),
            Self::Bit8 | Self::A8 => w,
            Self::Rgb16 => w * 2,
            Self::Rgb24 => w * 3,
            Self::Rgb32 | Self::Rgba => w * 4,
        }
    }

    pub fn needs_palette(self) -> bool {
        matches!(self, Self::Bit1Le | Self::Bit1Be | Self::Bit4Le | Self::Bit4Be | Self::Bit8)
    }
}

/// Converts one row of source pixels in `format` to `0xAARRGGBB` pixels.
pub(crate) fn pack_row(format: BitmapFormat, src: &[u8], dst: &mut [u32], palette: Option<&[u32]>) -> Result<()> {
    let lookup = |i: usize| -> Result<u32> {
        let p = palette.ok_or(CodecError::MissingPalette)?;
        if p.is_empty() {
            return Err(CodecError::MissingPalette);
        }
        Ok(p[i % p.len()] & 0x00ff_ffff)
    };
    match format {
        BitmapFormat::Rgb32 => {
            for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *d = u32::from_le_bytes([s[0], s[1], s[2], 0]);
            }
        }
        BitmapFormat::Rgba => {
            for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *d = u32::from_le_bytes(*s);
            }
        }
        BitmapFormat::Rgb24 => {
            for (d, s) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                *d = u32::from_le_bytes([s[0], s[1], s[2], 0]);
            }
        }
        BitmapFormat::Rgb16 => {
            for (d, s) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
                *d = rgb555_to_xrgb(u16::from_le_bytes(*s));
            }
        }
        BitmapFormat::A8 => {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = u32::from(s) << 24;
            }
        }
        BitmapFormat::Bit8 => {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = lookup(usize::from(s))?;
            }
        }
        BitmapFormat::Bit4Le | BitmapFormat::Bit4Be => {
            for (x, d) in dst.iter_mut().enumerate() {
                let byte = src[x / 2];
                let high_first = format == BitmapFormat::Bit4Be;
                let nibble = if (x % 2 == 0) == high_first { byte >> 4 } else { byte & 0x0f };
                *d = lookup(usize::from(nibble))?;
            }
        }
        BitmapFormat::Bit1Le | BitmapFormat::Bit1Be => {
            for (x, d) in dst.iter_mut().enumerate() {
                let byte = src[x / 8];
                let bit = if format == BitmapFormat::Bit1Be { 7 - (x % 8) } else { x % 8 };
                *d = lookup(usize::from((byte >> bit) & 1))?;
            }
        }
    }
    Ok(())
}

/// Decodes an uncompressed bitmap. Rows are bottom-up unless `top_down` is set.
pub fn decode_bitmap(
    format: BitmapFormat,
    width: u32,
    height: u32,
    stride: u32,
    top_down: bool,
    data: &[u8],
    palette: Option<&Palette>,
) -> Result<Pixmap> {
    check_dims(width, height)?;
    let stride = stride as usize;
    let row_bytes = format.row_bytes(width);
    if stride < row_bytes {
        return Err(CodecError::Corrupt("bitmap stride smaller than row"));
    }
    let needed = stride * (height as usize - 1) + row_bytes;
    if data.len() < needed {
        return Err(CodecError::Truncated);
    }
    let palette = palette.map(|p| p.entries.as_slice());
    if format.needs_palette() && palette.is_none_or(<[u32]>::is_empty) {
        return Err(CodecError::MissingPalette);
    }
    let pixel_format = match format {
        BitmapFormat::Rgba => PixelFormat::Argb32,
        BitmapFormat::A8 => PixelFormat::A8,
        _ => PixelFormat::Xrgb32,
    };
    let mut pixmap = Pixmap::new(width, height, pixel_format);
    for y in 0..height {
        let src_y = if top_down { y } else { height - 1 - y } as usize;
        let src = &data[src_y * stride..][..row_bytes];
        pack_row(format, src, pixmap.row_mut(y), palette)?;
    }
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb24_bottom_up_with_stride_padding() {
        let data = [1, 2, 3, 0, 4, 5, 6, 0];
        let img = decode_bitmap(BitmapFormat::Rgb24, 1, 2, 4, false, &data, None).unwrap();
        assert_eq!(img.data, vec![0x060504, 0x030201]);
    }

    #[test]
    fn one_bit_le_and_be() {
        let pal = Palette { unique: 0, entries: vec![0x000000, 0xffffff] };
        let le = decode_bitmap(BitmapFormat::Bit1Le, 3, 1, 1, true, &[0b001], Some(&pal)).unwrap();
        assert_eq!(le.data, vec![0xffffff, 0, 0]);
        let be = decode_bitmap(BitmapFormat::Bit1Be, 3, 1, 1, true, &[0b1000_0000], Some(&pal)).unwrap();
        assert_eq!(be.data, vec![0xffffff, 0, 0]);
    }

    #[test]
    fn truncated_and_missing_palette() {
        assert!(decode_bitmap(BitmapFormat::Rgb32, 2, 2, 8, true, &[0; 15], None).is_err());
        assert!(decode_bitmap(BitmapFormat::Bit8, 1, 1, 1, true, &[0], None).is_err());
    }
}
