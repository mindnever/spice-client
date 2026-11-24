//! Pure-Rust decoders for the image formats used by the SPICE display channel.
//!
//! Every decoder produces a [`Pixmap`]: a top-down, tightly packed image whose
//! pixels are `u32` values laid out as `0xAARRGGBB` (the same layout used by
//! SPICE's `32_xRGB`/`32_ARGB` surfaces and by `softbuffer`).

mod bitmap;
mod error;
pub mod glz;
mod jpeg;
pub mod lz;
mod lz4;
mod pixmap;
mod quic;

pub use bitmap::{BitmapFormat, decode_bitmap};
pub use error::CodecError;
pub use glz::{GlzWindow, decode_zlib_glz};
pub use jpeg::{decode_jpeg, decode_jpeg_alpha};
pub use lz::{Palette, decode_lz};
pub use lz4::decode_lz4;
pub use pixmap::{PixelFormat, Pixmap};
pub use quic::decode_quic;

pub type Result<T, E = CodecError> = std::result::Result<T, E>;
