use thiserror::Error;

/// Errors produced while decoding a compressed image.
#[derive(Debug, Error)]
pub enum CodecError {
    #[error("input truncated")]
    Truncated,
    #[error("bad magic number {0:#010x}")]
    BadMagic(u32),
    #[error("unsupported version {0:#x}")]
    BadVersion(u32),
    #[error("unsupported image type {0}")]
    UnsupportedType(u32),
    #[error("invalid image dimensions {width}x{height}")]
    BadDimensions { width: u32, height: u32 },
    #[error("corrupt compressed stream: {0}")]
    Corrupt(&'static str),
    #[error("palette required but missing")]
    MissingPalette,
    #[error("GLZ reference to image {0} not in dictionary window")]
    GlzMissingImage(u64),
    #[error("jpeg: {0}")]
    Jpeg(String),
}
