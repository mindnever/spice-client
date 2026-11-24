//! SPICE LZ4 images: `[top_down: u8][bitmap_fmt: u8]` followed by a sequence of
//! `[u32 BE compressed size][LZ4 block]`, decoded as one LZ4 *stream* (each
//! block may reference the output of previous blocks).

use crate::bitmap::{BitmapFormat, pack_row};
use crate::pixmap::check_dims;
use crate::{CodecError, PixelFormat, Pixmap, Result};

/// Decodes an `LZ4` image whose dimensions come from the image descriptor.
pub fn decode_lz4(data: &[u8], width: u32, height: u32) -> Result<Pixmap> {
    check_dims(width, height)?;
    let [top_down, fmt, ref rest @ ..] = *data else {
        return Err(CodecError::Truncated);
    };
    let format = BitmapFormat::from_u8(fmt)?;
    let bpp = match format {
        BitmapFormat::Rgb16 => 2,
        BitmapFormat::Rgb24 => 3,
        BitmapFormat::Rgb32 | BitmapFormat::Rgba => 4,
        _ => return Err(CodecError::UnsupportedType(u32::from(fmt))),
    };
    let row_bytes = width as usize * bpp;
    let mut raw = vec![0u8; row_bytes * height as usize];

    let mut input = rest;
    let mut pos = 0usize;
    while !input.is_empty() {
        let (len, tail) = input.split_first_chunk::<4>().ok_or(CodecError::Truncated)?;
        let len = u32::from_be_bytes(*len) as usize;
        let block = tail.get(..len).ok_or(CodecError::Truncated)?;
        input = &tail[len..];
        let (dict, out) = raw.split_at_mut(pos);
        let n = lz4_flex::block::decompress_into_with_dict(block, out, dict)
            .map_err(|_| CodecError::Corrupt("lz4 block"))?;
        if n == 0 {
            return Err(CodecError::Corrupt("empty lz4 block"));
        }
        pos += n;
    }
    if pos != raw.len() {
        return Err(CodecError::Corrupt("lz4 image size mismatch"));
    }

    let pixel_format = if format == BitmapFormat::Rgba { PixelFormat::Argb32 } else { PixelFormat::Xrgb32 };
    let mut pixmap = Pixmap::new(width, height, pixel_format);
    for (y, src) in raw.chunks_exact(row_bytes).enumerate() {
        pack_row(format, src, pixmap.row_mut(y as u32), None)?;
    }
    if top_down == 0 {
        pixmap.flip_vertical();
    }
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_streamed_blocks() {
        // 4x2 RGB32 image; second row references the first via the dictionary.
        let row: Vec<u8> = (0..16).collect();
        let first = lz4_flex::block::compress(&row);
        let second = lz4_flex::block::compress_with_dict(&row, &row);
        let mut data = vec![1, 8];
        for b in [&first, &second] {
            data.extend_from_slice(&(b.len() as u32).to_be_bytes());
            data.extend_from_slice(b);
        }
        let img = decode_lz4(&data, 4, 2).unwrap();
        assert_eq!(img.row(0), img.row(1));
        assert_eq!(img.data[0], 0x00_020100);
        assert!(decode_lz4(&data[..data.len() - 1], 4, 2).is_err());
    }
}
