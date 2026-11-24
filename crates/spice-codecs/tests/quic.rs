//! Bit-exactness tests for the QUIC decoder against spice-common's C codec.
//!
//! Fixtures in `tests/fixtures/quic/` were produced by a harness that encodes
//! synthetic images with spice-common `quic_encode` and decodes them again with
//! the C `quic_decode` (to RGB32 for RGB16/24/32 images, RGBA for RGBA). Each
//! case `<name>` (listed in `list.txt`) has two files:
//!
//! * `<name>.quic`: the encoded QUIC stream, exactly as sent on the wire.
//! * `<name>.expect`: little-endian u32 words: `0x50584551` ("QEXP"), width,
//!   height, format (0 = xRGB, 1 = ARGB), then `width * height` pixels as
//!   `0xAARRGGBB`, top-down — the C decoder's output.
//!
//! Names are `<type>_<pattern>_<width>x<height>`; patterns cover noise, smooth
//! gradients, flat blocks and vertical stripes (MELCODE runs), and widths above
//! 2048 (wait-mask level change mid-row).

use spice_codecs::{PixelFormat, decode_quic};
use std::path::{Path, PathBuf};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/quic")
}

struct Case {
    name: String,
    quic: Vec<u8>,
    width: u32,
    height: u32,
    format: PixelFormat,
    pixels: Vec<u32>,
}

fn cases() -> Vec<Case> {
    let dir = fixture_dir();
    let list = std::fs::read_to_string(dir.join("list.txt")).expect("list.txt");
    list.lines()
        .filter(|l| !l.is_empty())
        .map(|name| {
            let quic = std::fs::read(dir.join(format!("{name}.quic"))).expect("quic fixture");
            let expect = std::fs::read(dir.join(format!("{name}.expect"))).expect("expect fixture");
            let words: Vec<u32> =
                expect.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            assert_eq!(words[0], 0x5058_4551, "{name}: bad expect magic");
            let format = match words[3] {
                0 => PixelFormat::Xrgb32,
                1 => PixelFormat::Argb32,
                f => panic!("{name}: bad format {f}"),
            };
            Case { name: name.to_owned(), quic, width: words[1], height: words[2], format, pixels: words[4..].to_vec() }
        })
        .collect()
}

#[test]
fn matches_c_reference() {
    let cases = cases();
    assert!(cases.len() >= 20);
    for c in &cases {
        let p = decode_quic(&c.quic).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!((p.width, p.height, p.format), (c.width, c.height, c.format), "{}", c.name);
        assert_eq!(p.data.len(), c.pixels.len(), "{}", c.name);
        if let Some(i) = p.data.iter().zip(&c.pixels).position(|(a, b)| a != b) {
            panic!("{}: pixel {i} is {:#010x}, expected {:#010x}", c.name, p.data[i], c.pixels[i]);
        }
    }
}

#[test]
fn truncated_streams_are_rejected() {
    for c in &cases() {
        // The C decoder needs the whole stream (including its lookahead word);
        // dropping any whole word must fail cleanly.
        let words = c.quic.len() / 4;
        let step = (words / 40).max(1);
        for keep in (0..words).rev().step_by(step) {
            assert!(decode_quic(&c.quic[..keep * 4]).is_err(), "{}: {keep} words", c.name);
        }
    }
}
