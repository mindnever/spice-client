//! JPEG and JPEG+alpha images.

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::pixmap::check_dims;
use crate::{CodecError, PixelFormat, Pixmap, Result, lz};

/// Decodes a baseline/progressive JPEG to an xRGB pixmap.
///
/// Motion-JPEG frames (as sent in SPICE video streams) omit the Huffman
/// tables and rely on the standard ones; those are supplied automatically.
pub fn decode_jpeg(data: &[u8]) -> Result<Pixmap> {
    let patched;
    let data = if lacks_huffman_tables(data) {
        // An APP0 "AVI1" segment makes the decoder fall back to the standard
        // MJPEG tables (ITU T.81 annex K.3).
        patched = [&data[..2], b"\xff\xe0\x00\x07AVI1\x00", &data[2..]].concat();
        &patched[..]
    } else {
        data
    };
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA).set_strict_mode(false);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
    decoder.decode_headers().map_err(|e| CodecError::Jpeg(e.to_string()))?;
    let info = decoder.info().ok_or(CodecError::Truncated)?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    check_dims(width, height)?;
    let bgra = decoder.decode().map_err(|e| CodecError::Jpeg(e.to_string()))?;
    if bgra.len() != width as usize * height as usize * 4 {
        return Err(CodecError::Jpeg("unexpected output size".into()));
    }
    let pixels = bgra.as_chunks::<4>().0.iter().map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])).collect();
    Ok(Pixmap::from_data(width, height, PixelFormat::Xrgb32, pixels))
}

/// True if the JPEG header segments before the scan contain no DHT marker.
fn lacks_huffman_tables(data: &[u8]) -> bool {
    if !data.starts_with(&[0xff, 0xd8]) {
        return false;
    }
    let mut pos = 2;
    while let [0xff, marker, hi, lo, ..] = data[pos.min(data.len())..] {
        match marker {
            0xc4 => return false, // DHT
            0xda => return true,  // SOS: scan data starts
            0xff => pos += 1,     // fill byte
            _ => pos += 2 + usize::from(u16::from_be_bytes([hi, lo])),
        }
    }
    false
}

/// Decodes a `JPEG_ALPHA` image: a JPEG followed by an LZ `XXXA` alpha plane.
pub fn decode_jpeg_alpha(data: &[u8], jpeg_size: u32, top_down: bool) -> Result<Pixmap> {
    let (jpeg, alpha) = data.split_at_checked(jpeg_size as usize).ok_or(CodecError::Truncated)?;
    let mut pixmap = decode_jpeg(jpeg)?;
    lz::decode_alpha_into(alpha, &mut pixmap, top_down)?;
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_missing_huffman_tables() {
        let with_dht = [0xff, 0xd8, 0xff, 0xc4, 0x00, 0x02, 0xff, 0xda, 0x00, 0x02];
        let without = [0xff, 0xd8, 0xff, 0xdb, 0x00, 0x03, 0x00, 0xff, 0xda, 0x00, 0x02];
        assert!(!lacks_huffman_tables(&with_dht));
        assert!(lacks_huffman_tables(&without));
        assert!(!lacks_huffman_tables(&[0xff, 0xd8, 0xff]));
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode_jpeg(&[]).is_err());
        assert!(decode_jpeg(&[0xff, 0xd8, 0xff, 0x00, 1, 2, 3]).is_err());
        assert!(decode_jpeg_alpha(&[1, 2], 10, true).is_err());
    }
}
