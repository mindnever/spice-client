//! Cross-validation of the GLZ decoder against sequences produced by the real
//! spice-server `glz_encode`, all images of a sequence sharing one encoder
//! dictionary (so later images contain references into earlier ones, and the
//! encoder's window head advances, which drives client-side eviction).
//!
//! Fixture format (`tests/fixtures/glz/*.glzt`, all integers u32 little-endian):
//!
//! ```text
//! "GLZ1"
//! n_images
//! n_images x {
//!     type            LzImageType (RGB16 = 6, RGB24 = 7, RGB32 = 8, RGBA = 9)
//!     width height
//!     top_down        0 / 1
//!     enc_len
//!     enc[enc_len]                the complete GLZ stream (header + data)
//!     expected[width * height]    top-down 0xAARRGGBB source pixels (RGB16 expanded
//!                                 with the spice-common/spice-gtk 555 -> 888 formula)
//! }
//! ```
//!
//! Images are decoded in order through a single [`GlzWindow`]. RGB types
//! compare RGB and require alpha == 0; RGBA compares all four bytes. A file
//! name containing `_win<N>` means the encoder dictionary held about N images,
//! so the decoder window must not retain more than N + 1.

mod lz_fixture;

use spice_codecs::GlzWindow;

const LZ_RGBA: u32 = 9;

fn run_sequence(name: &str, data: &[u8]) -> Result<(), String> {
    let mut r = lz_fixture::Reader::new(data);
    assert_eq!(r.bytes(4), b"GLZ1", "bad fixture magic");
    let n = r.u32();
    let mut win = GlzWindow::new();
    for i in 0..n {
        let ty = r.u32();
        let width = r.u32();
        let height = r.u32();
        let top_down = r.u32() != 0;
        let enc_len = r.u32() as usize;
        let enc = r.bytes(enc_len);
        let expected = r.u32s(width as usize * height as usize);

        // Truncated input must fail without touching the window.
        let before = win.len();
        let cut = enc.len() * 2 / 3;
        if win.decode(&enc[..cut]).is_ok() || win.len() != before {
            return Err(format!("image {i}: truncated stream accepted or window modified"));
        }

        let img = win.decode(enc).map_err(|e| format!("image {i}: decode error: {e}"))?;
        if (img.width, img.height) != (width, height) {
            return Err(format!("image {i}: size {}x{} != {width}x{height}", img.width, img.height));
        }
        lz_fixture::compare(&img.data, &expected, width, ty == LZ_RGBA)
            .map_err(|e| format!("image {i} (type {ty}, top_down {top_down}): {e}"))?;
    }
    assert!(r.at_end(), "trailing fixture data");

    let n_win = name.split("_win").nth(1).and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next());
    if let Some(n_win) = n_win.and_then(|s| s.parse::<usize>().ok())
        && win.len() > n_win + 1
    {
        return Err(format!("window retains {} images, encoder window ~{n_win}", win.len()));
    }
    Ok(())
}

#[test]
fn glz_matches_c_encoder() {
    let files = lz_fixture::fixture_files("glz", "glzt");
    assert!(!files.is_empty(), "no GLZ fixtures found");
    let mut failures = Vec::new();
    for path in &files {
        let data = std::fs::read(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy();
        if let Err(e) = run_sequence(&name, &data) {
            failures.push(format!("{}: {e}", path.display()));
        }
    }
    println!("checked {} GLZ sequences", files.len());
    assert!(
        failures.is_empty(),
        "{} of {} GLZ sequences failed:\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

/// Corrupted images must decode or fail cleanly (never panic), and a failed
/// decode must leave the window usable for the rest of the sequence.
#[test]
fn glz_corrupted_streams_do_not_panic() {
    let mut seed = 0x0bad_5eed_1234_5678u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for path in lz_fixture::fixture_files("glz", "glzt") {
        let data = std::fs::read(&path).unwrap();
        let mut r = lz_fixture::Reader::new(&data);
        r.bytes(4);
        let n = r.u32();
        let mut images = Vec::new();
        for _ in 0..n {
            let (_ty, w, h, _td) = (r.u32(), r.u32(), r.u32(), r.u32());
            let enc_len = r.u32() as usize;
            images.push(r.bytes(enc_len));
            r.bytes(4 * w as usize * h as usize);
        }
        for _ in 0..20 {
            let mut win = GlzWindow::new();
            for enc in &images {
                let mut bad = enc.to_vec();
                if next() % 3 == 0 {
                    for _ in 0..1 + next() % 3 {
                        // header is 37 bytes; mostly corrupt the body
                        let pos = if next() % 6 == 0 { 0 } else { 37.min(bad.len()) };
                        let i = pos + (next() as usize) % (bad.len() - pos).max(1);
                        if i < bad.len() {
                            bad[i] = next() as u8;
                        }
                    }
                }
                let _ = win.decode(&bad);
            }
        }
    }
}
