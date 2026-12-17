//! Image decoding with the pixmap cache, palette cache and shared GLZ window.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use spice_codecs::{BitmapFormat, CodecError, GlzWindow, Palette, Pixmap};
use spice_proto::msg::display::{
    Brush, DrawOp, Image, ImageData, PaletteRef, Point, QMask, Rect, Source, bitmap_flags, image_flags,
};
use thiserror::Error;

use super::canvas::Mask;
use crate::SharedSurface;

/// How long a GLZ image waits for a referenced image decoded by another
/// display channel.
const GLZ_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub(crate) enum DrawError {
    #[error("image decoding failed: {0}")]
    Codec(#[from] CodecError),
    #[error("surface {0} does not exist")]
    MissingSurface(u32),
    #[error("image {0:#x} not in cache")]
    MissingImage(u64),
    #[error("palette {0:#x} not in cache")]
    MissingPalette(u64),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("unsupported composite operator {0:#x}")]
    CompositeOp(u8),
}

/// State shared by all display channels of a session (the server addresses
/// them through one pixmap cache id and one GLZ dictionary id).
#[derive(Debug, Default)]
pub(crate) struct DisplayShared {
    glz: Mutex<GlzWindow>,
    glz_added: Condvar,
    pixmaps: Mutex<HashMap<u64, CachedImage>>,
}

impl DisplayShared {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
struct CachedImage {
    pixmap: Arc<Pixmap>,
    lossy: bool,
}

/// Images decoded for one drawing command.
#[derive(Debug, Default)]
pub(crate) struct Prepared {
    /// Source image and the area of it to use.
    pub src: Option<(Arc<Pixmap>, Rect)>,
    /// Pattern brush image (the foreground brush of text).
    pub brush: Option<Arc<Pixmap>>,
    /// Pattern of the background brush of text.
    pub back_brush: Option<Arc<Pixmap>>,
    pub mask: Option<Mask>,
    /// Source and mask of a composite.
    pub composite_src: Option<Layer>,
    pub composite_mask: Option<Layer>,
}

/// A composite input: an image, or the part of a surface that is needed.
#[derive(Debug)]
pub(crate) struct Layer {
    pub pixmap: Arc<Pixmap>,
    /// Where `pixmap` starts within the whole image.
    pub offset: Point,
    /// Size of the whole image.
    pub size: (u32, u32),
}

/// Per-channel image state (palettes) plus access to the shared caches.
#[derive(Debug)]
pub(crate) struct ImageStore {
    shared: Arc<DisplayShared>,
    palettes: HashMap<u64, Arc<Palette>>,
}

impl ImageStore {
    pub(crate) fn new(shared: Arc<DisplayShared>) -> Self {
        Self { shared, palettes: HashMap::new() }
    }

    pub(crate) fn remove(&mut self, ids: &[u64]) {
        let mut cache = self.shared.pixmaps.lock().expect("cache lock");
        for id in ids {
            cache.remove(id);
        }
    }

    pub(crate) fn clear_pixmaps(&mut self) {
        self.shared.pixmaps.lock().expect("cache lock").clear();
    }

    pub(crate) fn remove_palette(&mut self, id: u64) {
        self.palettes.remove(&id);
    }

    pub(crate) fn clear_palettes(&mut self) {
        self.palettes.clear();
    }

    /// Decodes all images referenced by a drawing command.
    /// `bbox_size` is the width and height of the command's bounding box.
    pub(crate) fn prepare(
        &mut self,
        op: &DrawOp<'_>,
        bbox_size: (i32, i32),
        surfaces: impl Fn(u32) -> Option<SharedSurface>,
    ) -> Result<Prepared, DrawError> {
        let mut p = Prepared::default();
        let (src, brush, mask) = match op {
            DrawOp::Fill { brush, mask, .. } => (None, Some(brush), Some(mask)),
            DrawOp::Opaque { src, brush, mask, .. } | DrawOp::Rop3 { src, brush, mask, .. } => {
                (Some(src), Some(brush), Some(mask))
            }
            DrawOp::Copy { src, mask, .. } | DrawOp::Blend { src, mask, .. } => (Some(src), None, Some(mask)),
            DrawOp::Blackness { mask } | DrawOp::Whiteness { mask } | DrawOp::Invers { mask } => {
                (None, None, Some(mask))
            }
            DrawOp::Transparent { src, .. } | DrawOp::AlphaBlend { src, .. } => (Some(src), None, None),
            DrawOp::Stroke { brush, .. } => (None, Some(brush), None),
            DrawOp::Text { fore_brush, back_brush, .. } => {
                if let Brush::Pattern { image, .. } = back_brush {
                    p.back_brush = Some(self.image(image, &surfaces)?);
                }
                (None, Some(fore_brush), None)
            }
            DrawOp::Composite { src, mask, src_transform, mask_transform, src_origin, mask_origin, .. } => {
                let needed = |origin: &Point, transform: &Option<_>| {
                    transform.is_none().then(|| {
                        Rect::new(
                            origin.x,
                            origin.y,
                            origin.x.saturating_add(bbox_size.0),
                            origin.y.saturating_add(bbox_size.1),
                        )
                    })
                };
                p.composite_src = Some(self.layer(src, needed(src_origin, src_transform), &surfaces)?);
                if let Some(mask) = mask {
                    p.composite_mask = Some(self.layer(mask, needed(mask_origin, mask_transform), &surfaces)?);
                }
                (None, None, None)
            }
            DrawOp::CopyBits { .. } => (None, None, None),
        };
        if let Some(src) = src {
            p.src = self.source(src, &surfaces)?;
        }
        if let Some(Brush::Pattern { image, .. }) = brush {
            p.brush = Some(self.image(image, &surfaces)?);
        }
        if let Some(mask) = mask {
            p.mask = self.mask(mask, &surfaces)?;
        }
        Ok(p)
    }

    /// A composite input. From a surface only `needed` (in image
    /// coordinates) is copied when it lies inside the surface; transformed
    /// inputs (`needed` is `None`) take the whole surface.
    fn layer(
        &mut self,
        image: &Image<'_>,
        needed: Option<Rect>,
        surfaces: &impl Fn(u32) -> Option<SharedSurface>,
    ) -> Result<Layer, DrawError> {
        if let ImageData::Surface(id) = image.data {
            let surface = surfaces(id).ok_or(DrawError::MissingSurface(id))?;
            let surface = surface.lock().expect("surface lock");
            let size = (surface.width, surface.height);
            let bounds = Rect::new(0, 0, size.0 as i32, size.1 as i32);
            if let Some(area) = needed.filter(|r| !r.is_empty() && r.intersect(&bounds) == *r) {
                let (w, h) = (area.width() as u32, area.height() as u32);
                let mut crop = Pixmap::new(w, h, surface.format);
                for y in 0..h {
                    let row = surface.row(area.top as u32 + y);
                    crop.row_mut(y).copy_from_slice(&row[area.left as usize..area.right as usize]);
                }
                let offset = Point { x: area.left, y: area.top };
                return Ok(Layer { pixmap: Arc::new(crop), offset, size });
            }
            return Ok(Layer { pixmap: Arc::new(surface.clone()), offset: Point::default(), size });
        }
        let pixmap = self.image(image, surfaces)?;
        let size = (pixmap.width, pixmap.height);
        Ok(Layer { pixmap, offset: Point::default(), size })
    }

    fn source(
        &mut self,
        src: &Source<'_>,
        surfaces: &impl Fn(u32) -> Option<SharedSurface>,
    ) -> Result<Option<(Arc<Pixmap>, Rect)>, DrawError> {
        let Some(image) = &src.image else { return Ok(None) };
        if let ImageData::Surface(id) = image.data {
            // Copy only the needed area: the source may be the destination
            // surface itself, which is locked while drawing.
            let surface = surfaces(id).ok_or(DrawError::MissingSurface(id))?;
            let surface = surface.lock().expect("surface lock");
            let area = src.area.intersect(&Rect::new(0, 0, surface.width as i32, surface.height as i32));
            if area.is_empty() {
                return Ok(None);
            }
            let (w, h) = (area.width() as u32, area.height() as u32);
            let mut crop = Pixmap::new(w, h, surface.format);
            for y in 0..h {
                let row = surface.row(area.top as u32 + y);
                crop.row_mut(y).copy_from_slice(&row[area.left as usize..area.right as usize]);
            }
            // Express the requested area relative to the crop.
            let rel = src.area.translate(-area.left, -area.top);
            return Ok(Some((Arc::new(crop), rel)));
        }
        Ok(Some((self.image(image, surfaces)?, src.area)))
    }

    /// Decodes (or fetches from cache) an image, honouring its cache flags.
    pub(crate) fn image(
        &mut self,
        image: &Image<'_>,
        surfaces: &impl Fn(u32) -> Option<SharedSurface>,
    ) -> Result<Arc<Pixmap>, DrawError> {
        let desc = &image.descriptor;
        let pixmap = match &image.data {
            ImageData::FromCache => return self.cached(desc.id, false),
            ImageData::FromCacheLossless => return self.cached(desc.id, true),
            ImageData::Surface(id) => {
                let surface = surfaces(*id).ok_or(DrawError::MissingSurface(*id))?;
                Arc::new(surface.lock().expect("surface lock").clone())
            }
            data => {
                tracing::trace!(image_type = desc.image_type, desc.width, desc.height, "decoding image");
                match data {
                    // GLZ images are shared with the dictionary window, not copied.
                    ImageData::GlzRgb(d) => self.glz(|w| w.decode(d))?,
                    ImageData::ZlibGlzRgb { glz_size, data } => {
                        self.glz(|w| spice_codecs::decode_zlib_glz(w, *glz_size, data))?
                    }
                    data => Arc::new(self.decode(desc.width, desc.height, data)?),
                }
            }
        };
        let lossy = matches!(image.data, ImageData::Jpeg(_) | ImageData::JpegAlpha { .. });
        if desc.flags & (image_flags::CACHE_ME | image_flags::CACHE_REPLACE_ME) != 0 {
            let entry = CachedImage { pixmap: pixmap.clone(), lossy };
            self.shared.pixmaps.lock().expect("cache lock").insert(desc.id, entry);
        }
        Ok(pixmap)
    }

    fn cached(&self, id: u64, lossless: bool) -> Result<Arc<Pixmap>, DrawError> {
        let cache = self.shared.pixmaps.lock().expect("cache lock");
        match cache.get(&id) {
            Some(entry) if lossless && entry.lossy => Err(DrawError::MissingImage(id)),
            Some(entry) => Ok(entry.pixmap.clone()),
            None => Err(DrawError::MissingImage(id)),
        }
    }

    fn decode(&mut self, width: u32, height: u32, data: &ImageData<'_>) -> Result<Pixmap, DrawError> {
        Ok(match data {
            ImageData::Bitmap { format, flags, width, height, stride, palette, data } => {
                let palette = self.palette(palette, *flags)?;
                let format = BitmapFormat::from_u8(*format)?;
                let top_down = flags & bitmap_flags::TOP_DOWN != 0;
                spice_codecs::decode_bitmap(format, *width, *height, *stride, top_down, data, palette.as_deref())?
            }
            ImageData::Quic(d) => spice_codecs::decode_quic(d)?,
            ImageData::LzRgb(d) => spice_codecs::decode_lz(d, None)?,
            ImageData::LzPlt { flags, palette, data } => {
                let palette = self.palette(palette, *flags)?;
                spice_codecs::decode_lz(data, palette.as_deref())?
            }
            ImageData::Jpeg(d) => spice_codecs::decode_jpeg(d)?,
            ImageData::JpegAlpha { top_down, jpeg_size, data } => {
                spice_codecs::decode_jpeg_alpha(data, *jpeg_size, *top_down)?
            }
            ImageData::Lz4(d) => spice_codecs::decode_lz4(d, width, height)?,
            ImageData::Unknown(_) => return Err(DrawError::Unsupported("unknown image type")),
            ImageData::Surface(_)
            | ImageData::FromCache
            | ImageData::FromCacheLossless
            | ImageData::GlzRgb(_)
            | ImageData::ZlibGlzRgb { .. } => {
                unreachable!("handled by the caller")
            }
        })
    }

    /// Runs a GLZ decode, waiting (briefly) for images still being decoded
    /// by another display channel.
    fn glz(
        &self,
        mut decode: impl FnMut(&mut GlzWindow) -> spice_codecs::Result<Arc<Pixmap>>,
    ) -> Result<Arc<Pixmap>, DrawError> {
        let deadline = Instant::now() + GLZ_WAIT;
        let mut window = self.shared.glz.lock().expect("glz lock");
        loop {
            match decode(&mut window) {
                Ok(p) => {
                    self.shared.glz_added.notify_all();
                    return Ok(p);
                }
                Err(CodecError::GlzMissingImage(_)) if Instant::now() < deadline => {
                    let timeout = deadline.saturating_duration_since(Instant::now());
                    window = self.shared.glz_added.wait_timeout(window, timeout).expect("glz lock").0;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn palette(&mut self, palette: &PaletteRef, flags: u8) -> Result<Option<Arc<Palette>>, DrawError> {
        Ok(match palette {
            PaletteRef::None => None,
            PaletteRef::Cached(id) => Some(self.palettes.get(id).cloned().ok_or(DrawError::MissingPalette(*id))?),
            PaletteRef::Inline { unique, entries } => {
                let p = Arc::new(Palette { unique: *unique, entries: entries.clone() });
                if flags & bitmap_flags::PAL_CACHE_ME != 0 {
                    self.palettes.insert(*unique, p.clone());
                }
                Some(p)
            }
        })
    }

    /// Builds a 1-bit mask. Masks are normally palette-less 1bpp bitmaps;
    /// any other image is treated as "set where non-black".
    fn mask(
        &mut self,
        mask: &QMask<'_>,
        surfaces: &impl Fn(u32) -> Option<SharedSurface>,
    ) -> Result<Option<Mask>, DrawError> {
        let Some(image) = &mask.bitmap else { return Ok(None) };
        let bits = match &image.data {
            ImageData::Bitmap { format, flags, width, height, stride, data, .. }
                if matches!(BitmapFormat::from_u8(*format), Ok(BitmapFormat::Bit1Le | BitmapFormat::Bit1Be)) =>
            {
                let be = BitmapFormat::from_u8(*format)? == BitmapFormat::Bit1Be;
                let top_down = flags & bitmap_flags::TOP_DOWN != 0;
                let (w, h, stride) = (*width as usize, *height as usize, *stride as usize);
                if stride < w.div_ceil(8) || data.len() < stride * h {
                    return Err(CodecError::Truncated.into());
                }
                let mut bits = Vec::with_capacity(w * h);
                for y in 0..h {
                    let row = &data[if top_down { y } else { h - 1 - y } * stride..];
                    for x in 0..w {
                        let shift = if be { 7 - x % 8 } else { x % 8 };
                        bits.push(row[x / 8] >> shift & 1 != 0);
                    }
                }
                (*width, *height, bits)
            }
            _ => {
                let p = self.image(image, surfaces)?;
                (p.width, p.height, p.data.iter().map(|px| px & 0x00ff_ffff != 0).collect())
            }
        };
        let (width, height, bits) = bits;
        Ok(Some(Mask { width, height, bits, pos: mask.pos, invert: mask.invert }))
    }
}
