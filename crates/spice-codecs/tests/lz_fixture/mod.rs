//! Shared helpers for the fixture-based LZ / GLZ tests.
//!
//! Fixtures are produced by a C harness that links the reference encoders
//! (spice-common `lz.c`, spice-server `glz-encoder*.c`); see the format
//! descriptions in `tests/lz.rs` and `tests/glz.rs`.
//!
//! Besides the committed fixtures under `tests/fixtures/<kind>`, extra fixture
//! directories can be given in the `SPICE_CODECS_FIXTURES` environment variable
//! (colon separated), e.g. a full matrix generated in a scratch directory.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        let b = &self.data[self.pos..self.pos + n];
        self.pos += n;
        b
    }

    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }

    pub fn u32s(&mut self, n: usize) -> Vec<u32> {
        (0..n).map(|_| self.u32()).collect()
    }

    pub fn at_end(&self) -> bool {
        self.pos == self.data.len()
    }
}

/// All fixture files with extension `ext` in the committed directory plus any
/// directories listed in `SPICE_CODECS_FIXTURES`.
pub fn fixture_files(kind: &str, ext: &str) -> Vec<PathBuf> {
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(kind)];
    if let Ok(extra) = std::env::var("SPICE_CODECS_FIXTURES") {
        dirs.extend(extra.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    }
    let mut files = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == ext) {
                files.push(p);
            }
        }
    }
    files.sort();
    files
}

/// Compares decoded pixels; `full` compares all 32 bits, otherwise only RGB
/// is compared and the decoded alpha byte must be zero.
pub fn compare(got: &[u32], want: &[u32], width: u32, full: bool) -> Result<(), String> {
    if got.len() != want.len() {
        return Err(format!("pixel count {} != {}", got.len(), want.len()));
    }
    for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
        let ok = if full { g == w } else { g & 0x00ff_ffff == w & 0x00ff_ffff && g >> 24 == 0 };
        if !ok {
            let w_ = width as usize;
            return Err(format!("pixel ({}, {}): got {g:#010x}, want {w:#010x}", i % w_, i / w_));
        }
    }
    Ok(())
}
