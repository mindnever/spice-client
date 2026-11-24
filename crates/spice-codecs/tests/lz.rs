//! Cross-validation of the LZ decoder against streams produced by the real
//! spice-common `lz_encode`.
//!
//! Fixture format (`tests/fixtures/lz/*.lzt`, all integers u32 little-endian):
//!
//! ```text
//! "LZT1"
//! type            LzImageType (1..=11: PLT1_LE .. RGBA, XXXA, A8)
//! width height
//! top_down        0 / 1
//! n_palette       0 for RGB types
//! palette[n_palette]          entries as sent on the wire (high byte may be garbage)
//! enc_len
//! enc[enc_len]                the complete LZ stream (header + data), as sent
//! expected[width * height]    top-down 0xAARRGGBB, from the C `lz_decode` to RGB32
//!                             (RGBA / XXXA: to themselves into a zeroed buffer),
//!                             padding pixels of palette rows cropped
//! ```
//!
//! RGB32/RGB24/RGB16/palette types compare RGB and require alpha == 0; RGBA,
//! XXXA and A8 compare all four bytes.

mod lz_fixture;

use spice_codecs::{Palette, decode_lz};

/// Types >= RGBA (RGBA, XXXA, A8) carry meaningful alpha.
const LZ_RGBA: u32 = 9;

fn run_case(data: &[u8]) -> Result<(), String> {
    let mut r = lz_fixture::Reader::new(data);
    assert_eq!(r.bytes(4), b"LZT1", "bad fixture magic");
    let ty = r.u32();
    let width = r.u32();
    let height = r.u32();
    let top_down = r.u32() != 0;
    let n_pal = r.u32() as usize;
    let entries = r.u32s(n_pal);
    let enc_len = r.u32() as usize;
    let enc = r.bytes(enc_len);
    let expected = r.u32s(width as usize * height as usize);
    assert!(r.at_end(), "trailing fixture data");

    let palette = (n_pal > 0).then_some(Palette { unique: 1, entries });
    let img = decode_lz(enc, palette.as_ref()).map_err(|e| format!("decode error: {e}"))?;
    if (img.width, img.height) != (width, height) {
        return Err(format!("size {}x{} != {width}x{height}", img.width, img.height));
    }
    lz_fixture::compare(&img.data, &expected, width, ty >= LZ_RGBA)
        .map_err(|e| format!("type {ty} top_down {top_down}: {e}"))?;

    // Every strict prefix must fail cleanly (never panic, never succeed).
    let step = (enc.len() / 64).max(1);
    for cut in (0..enc.len()).step_by(step) {
        if decode_lz(&enc[..cut], palette.as_ref()).is_ok() {
            return Err(format!("truncated stream ({cut} of {} bytes) decoded", enc.len()));
        }
    }
    Ok(())
}

#[test]
fn lz_matches_c_encoder() {
    let files = lz_fixture::fixture_files("lz", "lzt");
    assert!(!files.is_empty(), "no LZ fixtures found");
    let mut failures = Vec::new();
    for path in &files {
        let data = std::fs::read(path).unwrap();
        if let Err(e) = run_case(&data) {
            failures.push(format!("{}: {e}", path.display()));
        }
    }
    println!("checked {} LZ cases", files.len());
    assert!(failures.is_empty(), "{} of {} LZ cases failed:\n{}", failures.len(), files.len(), failures.join("\n"));
}

/// Tiny deterministic PRNG for the corruption test.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Corrupted streams must decode or fail cleanly, never panic.
#[test]
fn lz_corrupted_streams_do_not_panic() {
    let mut seed = 0x1234_5678_9abc_def0u64;
    for path in lz_fixture::fixture_files("lz", "lzt") {
        let data = std::fs::read(&path).unwrap();
        let mut r = lz_fixture::Reader::new(&data);
        r.bytes(4);
        let _ty = r.u32();
        let (_w, _h, _td) = (r.u32(), r.u32(), r.u32());
        let n_pal = r.u32() as usize;
        let palette = (n_pal > 0).then(|| Palette { unique: 1, entries: r.u32s(n_pal) });
        let enc_len = r.u32() as usize;
        let enc = r.bytes(enc_len);
        for _ in 0..300 {
            let mut bad = enc.to_vec();
            for _ in 0..1 + xorshift(&mut seed) % 4 {
                // keep the 28-byte header mostly intact so the body gets exercised
                let pos = if xorshift(&mut seed).is_multiple_of(8) { 0 } else { 28.min(bad.len()) };
                let i = pos + (xorshift(&mut seed) as usize) % (bad.len() - pos).max(1);
                if i < bad.len() {
                    bad[i] = xorshift(&mut seed) as u8;
                }
            }
            let _ = decode_lz(&bad, palette.as_ref());
        }
    }
}

/// Hand-built stream: 65536 literal RGB16 pixels covering every value
/// (including the unused top bit), compared with the C 555 -> 888 formula
/// used by spice-common `lz_rgb16_to_rgb32` and spice-gtk.
#[test]
fn lz_rgb16_conversion_is_exact() {
    fn c_formula(s: u16) -> u32 {
        let (hi, lo) = ((s >> 8) as u8, s as u8);
        let mut g = ((hi << 6) | (lo >> 2)) & !0x07;
        g |= g >> 5;
        let r = ((hi << 1) & !0x07) | ((hi >> 4) & 0x07);
        let b = (lo << 3) | ((lo >> 2) & 0x07);
        (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
    }
    let mut enc = Vec::new();
    for w in [0x2020_5a4c_u32, 0x0001_0001, 6, 256, 256, 512, 1] {
        enc.extend_from_slice(&w.to_be_bytes());
    }
    for chunk in (0..=u16::MAX).collect::<Vec<_>>().chunks(32) {
        enc.push(chunk.len() as u8 - 1);
        for v in chunk {
            enc.extend_from_slice(&v.to_be_bytes());
        }
    }
    let img = decode_lz(&enc, None).unwrap();
    for (v, &px) in (0..=u16::MAX).zip(&img.data) {
        assert_eq!(px, c_formula(v), "rgb16 {v:#06x}");
    }
}
