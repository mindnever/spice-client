/// Whether the alpha byte of each pixel is meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Alpha byte is undefined and must be ignored (treated as opaque).
    Xrgb32,
    /// Alpha byte is a straight/premultiplied alpha as delivered by the server.
    Argb32,
    /// Only the alpha byte is meaningful (`0xAA000000`): A8 images and surfaces.
    A8,
}

/// A decoded, top-down image with pixels stored as `0xAARRGGBB`.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixmap {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: Vec<u32>,
}

/// Upper bound on decoded image size (pixels) to guard against hostile input.
pub(crate) const MAX_PIXELS: u64 = 1 << 28;

impl Pixmap {
    /// Creates a zero-filled pixmap.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Self {
        Self { width, height, format, data: vec![0; width as usize * height as usize] }
    }

    pub(crate) fn checked_new(width: u32, height: u32, format: PixelFormat) -> crate::Result<Self> {
        check_dims(width, height)?;
        Ok(Self::new(width, height, format))
    }

    pub fn from_data(width: u32, height: u32, format: PixelFormat, data: Vec<u32>) -> Self {
        assert_eq!(data.len(), width as usize * height as usize, "pixmap size mismatch");
        Self { width, height, format, data }
    }

    #[inline]
    pub fn row(&self, y: u32) -> &[u32] {
        let w = self.width as usize;
        &self.data[y as usize * w..][..w]
    }

    #[inline]
    pub fn row_mut(&mut self, y: u32) -> &mut [u32] {
        let w = self.width as usize;
        &mut self.data[y as usize * w..][..w]
    }

    /// Reverses the row order in place (bottom-up -> top-down).
    pub fn flip_vertical(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        for y in 0..h / 2 {
            let (top, bottom) = self.data.split_at_mut((h - 1 - y) * w);
            top[y * w..][..w].swap_with_slice(&mut bottom[..w]);
        }
    }
}

impl std::fmt::Debug for Pixmap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pixmap")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

pub(crate) fn check_dims(width: u32, height: u32) -> crate::Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(crate::CodecError::BadDimensions { width, height });
    }
    Ok(())
}

/// Expands a 15-bit `x1r5g5b5` pixel to `0xFFRRGGBB`-style xRGB (alpha left 0).
#[inline]
pub(crate) fn rgb555_to_xrgb(p: u16) -> u32 {
    let r = u32::from((p >> 10) & 0x1f);
    let g = u32::from((p >> 5) & 0x1f);
    let b = u32::from(p & 0x1f);
    let r = (r << 3) | (r >> 2);
    let g = (g << 3) | (g >> 2);
    let b = (b << 3) | (b >> 2);
    (r << 16) | (g << 8) | b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_odd_height() {
        let mut p = Pixmap::from_data(2, 3, PixelFormat::Xrgb32, vec![1, 2, 3, 4, 5, 6]);
        p.flip_vertical();
        assert_eq!(p.data, vec![5, 6, 3, 4, 1, 2]);
    }

    #[test]
    fn rgb555() {
        assert_eq!(rgb555_to_xrgb(0x7fff), 0x00ff_ffff);
        assert_eq!(rgb555_to_xrgb(0x7c00), 0x00ff_0000);
        assert_eq!(rgb555_to_xrgb(0), 0);
    }
}
