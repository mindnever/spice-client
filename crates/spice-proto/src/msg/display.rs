//! Display channel messages: surfaces, drawing commands, images and streams.

use crate::{ClientMessage, ProtoError, Reader, Result, Writer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self { x: r.i32()?, y: r.i32()? })
    }
}

/// A point in 28.4 fixed point, as used by paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PointFix {
    pub x: i32,
    pub y: i32,
}

impl PointFix {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self { x: r.i32()?, y: r.i32()? })
    }
}

/// An axis-aligned rectangle; `right`/`bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub top: i32,
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { top, left, bottom, right }
    }

    pub fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self { top: r.i32()?, left: r.i32()?, bottom: r.i32()?, right: r.i32()? })
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect {
            top: self.top.max(o.top),
            left: self.left.max(o.left),
            bottom: self.bottom.min(o.bottom),
            right: self.right.min(o.right),
        }
    }

    /// Smallest rectangle containing both (an empty rect acts as identity).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect {
            top: self.top.min(o.top),
            left: self.left.min(o.left),
            bottom: self.bottom.max(o.bottom),
            right: self.right.max(o.right),
        }
    }

    pub fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect { top: self.top + dy, left: self.left + dx, bottom: self.bottom + dy, right: self.right + dx }
    }
}

/// Clipping region of a drawing command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clip {
    None,
    Rects(Vec<Rect>),
}

impl Clip {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.u8()? {
            0 => Ok(Self::None),
            1 => {
                let n = r.u32()? as usize;
                Ok(Self::Rects(r.array(n, 16, Rect::read)?))
            }
            _ => Err(ProtoError::Invalid("clip type")),
        }
    }
}

/// Target surface, bounding box and clip of a drawing command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayBase {
    pub surface_id: u32,
    pub bbox: Rect,
    pub clip: Clip,
}

impl DisplayBase {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self { surface_id: r.u32()?, bbox: Rect::read(r)?, clip: Clip::read(r)? })
    }
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

/// `image_type` values.
pub mod image_type {
    pub const BITMAP: u8 = 0;
    pub const QUIC: u8 = 1;
    pub const LZ_PLT: u8 = 100;
    pub const LZ_RGB: u8 = 101;
    pub const GLZ_RGB: u8 = 102;
    pub const FROM_CACHE: u8 = 103;
    pub const SURFACE: u8 = 104;
    pub const JPEG: u8 = 105;
    pub const FROM_CACHE_LOSSLESS: u8 = 106;
    pub const ZLIB_GLZ_RGB: u8 = 107;
    pub const JPEG_ALPHA: u8 = 108;
    pub const LZ4: u8 = 109;
}

/// `image_flags`.
pub mod image_flags {
    pub const CACHE_ME: u8 = 1 << 0;
    pub const HIGH_BITS_SET: u8 = 1 << 1;
    pub const CACHE_REPLACE_ME: u8 = 1 << 2;
}

/// `bitmap_flags`.
pub mod bitmap_flags {
    pub const PAL_CACHE_ME: u8 = 1 << 0;
    pub const PAL_FROM_CACHE: u8 = 1 << 1;
    pub const TOP_DOWN: u8 = 1 << 2;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDescriptor {
    pub id: u64,
    pub image_type: u8,
    pub flags: u8,
    pub width: u32,
    pub height: u32,
}

/// The palette attached to an indexed image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteRef {
    None,
    Inline { unique: u64, entries: Vec<u32> },
    Cached(u64),
}

impl PaletteRef {
    fn read(r: &mut Reader<'_>, flags: u8) -> Result<Self> {
        if flags & bitmap_flags::PAL_FROM_CACHE != 0 {
            return Ok(Self::Cached(r.u64()?));
        }
        let Some(mut p) = r.ptr()? else { return Ok(Self::None) };
        let unique = p.u64()?;
        let n = p.u16()? as usize;
        Ok(Self::Inline { unique, entries: p.array(n, 4, Reader::u32)? })
    }
}

/// Image payload, borrowing compressed data from the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageData<'a> {
    Bitmap { format: u8, flags: u8, width: u32, height: u32, stride: u32, palette: PaletteRef, data: &'a [u8] },
    Quic(&'a [u8]),
    LzRgb(&'a [u8]),
    GlzRgb(&'a [u8]),
    LzPlt { flags: u8, palette: PaletteRef, data: &'a [u8] },
    ZlibGlzRgb { glz_size: u32, data: &'a [u8] },
    Jpeg(&'a [u8]),
    JpegAlpha { top_down: bool, jpeg_size: u32, data: &'a [u8] },
    Lz4(&'a [u8]),
    Surface(u32),
    FromCache,
    FromCacheLossless,
    Unknown(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image<'a> {
    pub descriptor: ImageDescriptor,
    pub data: ImageData<'a>,
}

impl<'a> Image<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        let descriptor =
            ImageDescriptor { id: r.u64()?, image_type: r.u8()?, flags: r.u8()?, width: r.u32()?, height: r.u32()? };
        let binary = |r: &mut Reader<'a>| -> Result<&'a [u8]> {
            let size = r.u32()? as usize;
            r.bytes(size)
        };
        use image_type as t;
        let data = match descriptor.image_type {
            t::BITMAP => {
                let format = r.u8()?;
                let flags = r.u8()?;
                let (width, height, stride) = (r.u32()?, r.u32()?, r.u32()?);
                let palette = PaletteRef::read(r, flags)?;
                let len = (stride as usize).checked_mul(height as usize).ok_or(ProtoError::Truncated)?;
                ImageData::Bitmap { format, flags, width, height, stride, palette, data: r.bytes(len)? }
            }
            t::QUIC => ImageData::Quic(binary(r)?),
            t::LZ_RGB => ImageData::LzRgb(binary(r)?),
            t::GLZ_RGB => ImageData::GlzRgb(binary(r)?),
            t::JPEG => ImageData::Jpeg(binary(r)?),
            t::LZ4 => ImageData::Lz4(binary(r)?),
            t::LZ_PLT => {
                let flags = r.u8()?;
                let size = r.u32()? as usize;
                let palette = PaletteRef::read(r, flags)?;
                ImageData::LzPlt { flags, palette, data: r.bytes(size)? }
            }
            t::ZLIB_GLZ_RGB => {
                let glz_size = r.u32()?;
                ImageData::ZlibGlzRgb { glz_size, data: binary(r)? }
            }
            t::JPEG_ALPHA => {
                let flags = r.u8()?;
                let jpeg_size = r.u32()?;
                ImageData::JpegAlpha { top_down: flags & 1 != 0, jpeg_size, data: binary(r)? }
            }
            t::SURFACE => ImageData::Surface(r.u32()?),
            t::FROM_CACHE => ImageData::FromCache,
            t::FROM_CACHE_LOSSLESS => ImageData::FromCacheLossless,
            other => ImageData::Unknown(other),
        };
        Ok(Self { descriptor, data })
    }

    fn read_ptr(r: &mut Reader<'a>) -> Result<Option<Self>> {
        r.ptr()?.map(|mut p| Self::read(&mut p)).transpose()
    }
}

// ---------------------------------------------------------------------------
// Brushes, masks and drawing commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Brush<'a> {
    None,
    Solid(u32),
    Pattern { image: Image<'a>, pos: Point },
}

impl<'a> Brush<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        Ok(match r.u8()? {
            0 => Self::None,
            1 => Self::Solid(r.u32()?),
            2 => {
                let image = Image::read_ptr(r)?.ok_or(ProtoError::Invalid("null pattern image"))?;
                Self::Pattern { image, pos: Point::read(r)? }
            }
            _ => return Err(ProtoError::Invalid("brush type")),
        })
    }
}

/// A 1-bit mask restricting where a drawing command applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QMask<'a> {
    pub invert: bool,
    pub pos: Point,
    pub bitmap: Option<Image<'a>>,
}

impl<'a> QMask<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        Ok(Self { invert: r.u8()? & 1 != 0, pos: Point::read(r)?, bitmap: Image::read_ptr(r)? })
    }
}

/// `ropd` raster-operation descriptor bits.
pub mod ropd {
    pub const INVERS_SRC: u16 = 1 << 0;
    pub const INVERS_BRUSH: u16 = 1 << 1;
    pub const INVERS_DEST: u16 = 1 << 2;
    pub const OP_PUT: u16 = 1 << 3;
    pub const OP_OR: u16 = 1 << 4;
    pub const OP_AND: u16 = 1 << 5;
    pub const OP_XOR: u16 = 1 << 6;
    pub const OP_BLACKNESS: u16 = 1 << 7;
    pub const OP_WHITENESS: u16 = 1 << 8;
    pub const OP_INVERS: u16 = 1 << 9;
    pub const INVERS_RES: u16 = 1 << 10;
}

/// `alpha_flags`.
pub mod alpha_flags {
    pub const DEST_HAS_ALPHA: u8 = 1 << 0;
    pub const SRC_SURFACE_HAS_ALPHA: u8 = 1 << 1;
}

/// Source image + area shared by several drawing commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source<'a> {
    pub image: Option<Image<'a>>,
    pub area: Rect,
}

impl<'a> Source<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        Ok(Self { image: Image::read_ptr(r)?, area: Rect::read(r)? })
    }
}

/// `path_flags` of a path segment.
pub mod path_flags {
    pub const BEGIN: u8 = 1 << 0;
    pub const END: u8 = 1 << 1;
    pub const CLOSE: u8 = 1 << 3;
    pub const BEZIER: u8 = 1 << 4;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSegment {
    pub flags: u8,
    pub points: Vec<PointFix>,
}

/// `line_flags`.
pub mod line_flags {
    pub const START_WITH_GAP: u8 = 1 << 2;
    pub const STYLED: u8 = 1 << 3;
}

/// Line style: dash and gap lengths (28.4 fixed point), used when `STYLED` is set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineAttr {
    pub flags: u8,
    pub style: Vec<i32>,
}

impl LineAttr {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let flags = r.u8()?;
        let mut style = Vec::new();
        if flags & line_flags::STYLED != 0 {
            let n = usize::from(r.u8()?);
            if let Some(mut p) = r.ptr()? {
                style = p.array(n, 4, Reader::i32)?;
            }
        }
        Ok(Self { flags, style })
    }
}

/// `string_flags`.
pub mod string_flags {
    pub const RASTER_A1: u8 = 1 << 0;
    pub const RASTER_A4: u8 = 1 << 1;
    pub const RASTER_A8: u8 = 1 << 2;
    pub const RASTER_TOP_DOWN: u8 = 1 << 3;
}

/// A rasterised glyph with 1, 4 or 8 bits of coverage per pixel. Rows are
/// bottom-up unless the string has `RASTER_TOP_DOWN`; each row is padded to a byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph<'a> {
    pub render_pos: Point,
    pub glyph_origin: Point,
    pub width: u16,
    pub height: u16,
    pub data: &'a [u8],
}

/// The glyphs of a text drawing command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphString<'a> {
    pub flags: u8,
    /// Bits per pixel: 1, 4 or 8; 0 for vector glyphs, which carry no data.
    pub bpp: u8,
    pub glyphs: Vec<Glyph<'a>>,
}

impl<'a> GlyphString<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        let count = usize::from(r.u16()?);
        let flags = r.u8()?;
        let bpp = if flags & string_flags::RASTER_A1 != 0 {
            1
        } else if flags & string_flags::RASTER_A4 != 0 {
            4
        } else if flags & string_flags::RASTER_A8 != 0 {
            8
        } else {
            return Ok(Self { flags, bpp: 0, glyphs: Vec::new() });
        };
        let glyphs = r.array(count, 20, |r| {
            let (render_pos, glyph_origin) = (Point::read(r)?, Point::read(r)?);
            let (width, height) = (r.u16()?, r.u16()?);
            let row = (usize::from(bpp) * usize::from(width)).div_ceil(8);
            let data = r.bytes(row * usize::from(height))?;
            Ok(Glyph { render_pos, glyph_origin, width, height, data })
        })?;
        Ok(Self { flags, bpp, glyphs })
    }
}

/// `composite_flags`. The low byte is a Render/pixman operator.
pub mod composite_flags {
    pub const OP_MASK: u32 = 0xff;
    pub const SRC_FILTER_SHIFT: u32 = 8;
    pub const MASK_FILTER_SHIFT: u32 = 11;
    pub const SRC_REPEAT_SHIFT: u32 = 14;
    pub const MASK_REPEAT_SHIFT: u32 = 16;
    pub const COMPONENT_ALPHA: u32 = 1 << 18;
    pub const HAS_MASK: u32 = 1 << 19;
    pub const HAS_SRC_TRANSFORM: u32 = 1 << 20;
    pub const HAS_MASK_TRANSFORM: u32 = 1 << 21;
    pub const SOURCE_OPAQUE: u32 = 1 << 22;
    pub const MASK_OPAQUE: u32 = 1 << 23;
    pub const DEST_OPAQUE: u32 = 1 << 24;
}

/// An affine transform in 16.16 fixed point: `[t00 t01 t02; t10 t11 t12]`.
pub type Transform = [i32; 6];

fn read_transform(r: &mut Reader<'_>) -> Result<Transform> {
    let mut t = [0; 6];
    for v in &mut t {
        *v = r.i32()?;
    }
    Ok(t)
}

fn read_point16(r: &mut Reader<'_>) -> Result<Point> {
    Ok(Point { x: r.i16()?.into(), y: r.i16()?.into() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawOp<'a> {
    Fill {
        brush: Brush<'a>,
        rop: u16,
        mask: QMask<'a>,
    },
    Opaque {
        src: Source<'a>,
        brush: Brush<'a>,
        rop: u16,
        scale_mode: u8,
        mask: QMask<'a>,
    },
    Copy {
        src: Source<'a>,
        rop: u16,
        scale_mode: u8,
        mask: QMask<'a>,
    },
    Blend {
        src: Source<'a>,
        rop: u16,
        scale_mode: u8,
        mask: QMask<'a>,
    },
    Blackness {
        mask: QMask<'a>,
    },
    Whiteness {
        mask: QMask<'a>,
    },
    Invers {
        mask: QMask<'a>,
    },
    Rop3 {
        src: Source<'a>,
        brush: Brush<'a>,
        rop3: u8,
        scale_mode: u8,
        mask: QMask<'a>,
    },
    Transparent {
        src: Source<'a>,
        src_color: u32,
        true_color: u32,
    },
    AlphaBlend {
        flags: u8,
        alpha: u8,
        src: Source<'a>,
    },
    CopyBits {
        src_pos: Point,
    },
    Stroke {
        path: Vec<PathSegment>,
        attr: LineAttr,
        brush: Brush<'a>,
        fore_mode: u16,
        back_mode: u16,
    },
    Text {
        string: GlyphString<'a>,
        back_area: Rect,
        fore_brush: Brush<'a>,
        back_brush: Brush<'a>,
        fore_mode: u16,
        back_mode: u16,
    },
    Composite {
        flags: u32,
        src: Image<'a>,
        mask: Option<Image<'a>>,
        src_transform: Option<Transform>,
        mask_transform: Option<Transform>,
        src_origin: Point,
        mask_origin: Point,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draw<'a> {
    pub base: DisplayBase,
    pub op: DrawOp<'a>,
}

impl<'a> Draw<'a> {
    fn read(ty: u16, r: &mut Reader<'a>) -> Result<Self> {
        let base = DisplayBase::read(r)?;
        let op = match ty {
            104 => DrawOp::CopyBits { src_pos: Point::read(r)? },
            302 => DrawOp::Fill { brush: Brush::read(r)?, rop: r.u16()?, mask: QMask::read(r)? },
            303 => DrawOp::Opaque {
                src: Source::read(r)?,
                brush: Brush::read(r)?,
                rop: r.u16()?,
                scale_mode: r.u8()?,
                mask: QMask::read(r)?,
            },
            304 | 305 => {
                let (src, rop, scale_mode, mask) = (Source::read(r)?, r.u16()?, r.u8()?, QMask::read(r)?);
                if ty == 304 {
                    DrawOp::Copy { src, rop, scale_mode, mask }
                } else {
                    DrawOp::Blend { src, rop, scale_mode, mask }
                }
            }
            306 => DrawOp::Blackness { mask: QMask::read(r)? },
            307 => DrawOp::Whiteness { mask: QMask::read(r)? },
            308 => DrawOp::Invers { mask: QMask::read(r)? },
            309 => DrawOp::Rop3 {
                src: Source::read(r)?,
                brush: Brush::read(r)?,
                rop3: r.u8()?,
                scale_mode: r.u8()?,
                mask: QMask::read(r)?,
            },
            310 => {
                let mut p = r.ptr()?.ok_or(ProtoError::Invalid("null stroke path"))?;
                let n = p.u32()? as usize;
                let path = p.array(n, 5, |r| {
                    let flags = r.u8()?;
                    let count = r.u32()? as usize;
                    Ok(PathSegment { flags, points: r.array(count, 8, PointFix::read)? })
                })?;
                DrawOp::Stroke {
                    path,
                    attr: LineAttr::read(r)?,
                    brush: Brush::read(r)?,
                    fore_mode: r.u16()?,
                    back_mode: r.u16()?,
                }
            }
            311 => {
                let mut p = r.ptr()?.ok_or(ProtoError::Invalid("null text string"))?;
                DrawOp::Text {
                    string: GlyphString::read(&mut p)?,
                    back_area: Rect::read(r)?,
                    fore_brush: Brush::read(r)?,
                    back_brush: Brush::read(r)?,
                    fore_mode: r.u16()?,
                    back_mode: r.u16()?,
                }
            }
            312 => DrawOp::Transparent { src: Source::read(r)?, src_color: r.u32()?, true_color: r.u32()? },
            313 => {
                let (flags, alpha) = (r.u8()?, r.u8()?);
                DrawOp::AlphaBlend { flags, alpha, src: Source::read(r)? }
            }
            318 => {
                use composite_flags as f;
                let flags = r.u32()?;
                let src = Image::read_ptr(r)?.ok_or(ProtoError::Invalid("null composite source"))?;
                let mask = if flags & f::HAS_MASK != 0 { Image::read_ptr(r)? } else { None };
                let src_transform = (flags & f::HAS_SRC_TRANSFORM != 0).then(|| read_transform(r)).transpose()?;
                let mask_transform = (flags & f::HAS_MASK_TRANSFORM != 0).then(|| read_transform(r)).transpose()?;
                DrawOp::Composite {
                    flags,
                    src,
                    mask,
                    src_transform,
                    mask_transform,
                    src_origin: read_point16(r)?,
                    mask_origin: read_point16(r)?,
                }
            }
            _ => unreachable!("not a draw message"),
        };
        Ok(Self { base, op })
    }
}

// ---------------------------------------------------------------------------
// Surfaces, streams, monitors
// ---------------------------------------------------------------------------

/// `surface_fmt`.
pub mod surface_format {
    pub const A1: u32 = 1;
    pub const A8: u32 = 8;
    pub const RGB555: u32 = 16;
    pub const XRGB32: u32 = 32;
    pub const RGB565: u32 = 80;
    pub const ARGB32: u32 = 96;
}

/// `surface_flags`.
pub mod surface_flags {
    pub const PRIMARY: u32 = 1 << 0;
    pub const STREAMING_MODE: u32 = 1 << 1;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceCreate {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub flags: u32,
}

/// `video_codec_type`.
pub mod video_codec {
    pub const MJPEG: u8 = 1;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCreate {
    pub surface_id: u32,
    pub id: u32,
    pub top_down: bool,
    pub codec_type: u8,
    pub stream_width: u32,
    pub stream_height: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub dest: Rect,
    pub clip: Clip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub monitor_id: u32,
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg<'a> {
    Mode,
    Mark,
    Reset,
    Draw(Box<Draw<'a>>),
    InvalList(Vec<u64>),
    InvalAllPixmaps,
    InvalPalette(u64),
    InvalAllPalettes,
    StreamCreate(StreamCreate),
    StreamData { id: u32, mm_time: u32, dest: Option<(u32, u32, Rect)>, data: &'a [u8] },
    StreamClip { id: u32, clip: Clip },
    StreamDestroy(u32),
    StreamDestroyAll,
    SurfaceCreate(SurfaceCreate),
    SurfaceDestroy(u32),
    MonitorsConfig { max_allowed: u16, heads: Vec<Head> },
    Other(u16),
}

impl<'a> ServerMsg<'a> {
    pub fn decode(ty: u16, body: &'a [u8]) -> Result<Self> {
        let r = &mut Reader::new(body);
        Ok(match ty {
            101 => Self::Mode,
            102 => Self::Mark,
            103 => Self::Reset,
            104 | 302..=313 | 318 => Self::Draw(Box::new(Draw::read(ty, r)?)),
            105 => {
                let n = r.u16()? as usize;
                Self::InvalList(r.array(n, 9, |r| {
                    let _resource_type = r.u8()?;
                    r.u64()
                })?)
            }
            106 => Self::InvalAllPixmaps,
            107 => Self::InvalPalette(r.u64()?),
            108 => Self::InvalAllPalettes,
            122 => {
                let surface_id = r.u32()?;
                let id = r.u32()?;
                let top_down = r.u8()? & 1 != 0;
                let codec_type = r.u8()?;
                let _stamp = r.u64()?;
                Self::StreamCreate(StreamCreate {
                    surface_id,
                    id,
                    top_down,
                    codec_type,
                    stream_width: r.u32()?,
                    stream_height: r.u32()?,
                    src_width: r.u32()?,
                    src_height: r.u32()?,
                    dest: Rect::read(r)?,
                    clip: Clip::read(r)?,
                })
            }
            123 => {
                let (id, mm_time) = (r.u32()?, r.u32()?);
                let size = r.u32()? as usize;
                Self::StreamData { id, mm_time, dest: None, data: r.bytes(size)? }
            }
            124 => Self::StreamClip { id: r.u32()?, clip: Clip::read(r)? },
            125 => Self::StreamDestroy(r.u32()?),
            126 => Self::StreamDestroyAll,
            314 => Self::SurfaceCreate(SurfaceCreate {
                surface_id: r.u32()?,
                width: r.u32()?,
                height: r.u32()?,
                format: r.u32()?,
                flags: r.u32()?,
            }),
            315 => Self::SurfaceDestroy(r.u32()?),
            316 => {
                let (id, mm_time) = (r.u32()?, r.u32()?);
                let (width, height) = (r.u32()?, r.u32()?);
                let dest = Rect::read(r)?;
                let size = r.u32()? as usize;
                Self::StreamData { id, mm_time, dest: Some((width, height, dest)), data: r.bytes(size)? }
            }
            317 => {
                let count = r.u16()? as usize;
                let max_allowed = r.u16()?;
                let heads = r.array(count, 28, |r| {
                    Ok(Head {
                        monitor_id: r.u32()?,
                        surface_id: r.u32()?,
                        width: r.u32()?,
                        height: r.u32()?,
                        x: r.u32()?,
                        y: r.u32()?,
                        flags: r.u32()?,
                    })
                })?;
                Self::MonitorsConfig { max_allowed, heads }
            }
            other => Self::Other(other),
        })
    }
}

/// `image_compression` values for `PREFERRED_COMPRESSION`.
pub mod image_compression {
    pub const OFF: u8 = 1;
    pub const AUTO_GLZ: u8 = 2;
    pub const AUTO_LZ: u8 = 3;
    pub const QUIC: u8 = 4;
    pub const GLZ: u8 = 5;
    pub const LZ: u8 = 6;
    pub const LZ4: u8 = 7;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMsg {
    Init { pixmap_cache_id: u8, pixmap_cache_size: i64, glz_dictionary_id: u8, glz_window_size: i32 },
    PreferredCompression(u8),
}

impl ClientMessage for ClientMsg {
    fn msg_type(&self) -> u16 {
        match self {
            Self::Init { .. } => 101,
            Self::PreferredCompression(_) => 103,
        }
    }

    fn encode_body(&self, w: &mut Writer) {
        match *self {
            Self::Init { pixmap_cache_id, pixmap_cache_size, glz_dictionary_id, glz_window_size } => {
                w.u8(pixmap_cache_id).i64(pixmap_cache_size).u8(glz_dictionary_id).i32(glz_window_size);
            }
            Self::PreferredCompression(c) => {
                w.u8(c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(w: &mut Writer) {
        w.u32(0).i32(0).i32(0).i32(2).i32(2); // surface 0, bbox top,left,bottom,right
        w.u8(1).u32(1).i32(0).i32(0).i32(1).i32(1); // clip: one rect
    }

    #[test]
    fn draw_copy_with_bitmap() {
        let mut w = Writer::new();
        base(&mut w);
        let ptr_at = w.len();
        w.u32(0); // src_bitmap pointer, patched below
        w.i32(0).i32(0).i32(2).i32(2); // src_area
        w.u16(ropd::OP_PUT).u8(1); // rop, scale
        w.u8(0).i32(0).i32(0).u32(0); // mask: none
        let image_at = w.len() as u32;
        w.patch_u32(ptr_at, image_at);
        w.u64(5).u8(image_type::BITMAP).u8(image_flags::CACHE_ME).u32(2).u32(2);
        w.u8(8).u8(bitmap_flags::TOP_DOWN).u32(2).u32(2).u32(8).u32(0); // 32bit, no palette
        w.bytes(&[0xaa; 16]);
        let body = w.into_inner();

        let ServerMsg::Draw(draw) = ServerMsg::decode(304, &body).unwrap() else { panic!() };
        assert_eq!(draw.base.clip, Clip::Rects(vec![Rect::new(0, 0, 1, 1)]));
        let DrawOp::Copy { src, rop, mask, .. } = draw.op else { panic!() };
        assert_eq!(rop, ropd::OP_PUT);
        assert!(mask.bitmap.is_none());
        let image = src.image.unwrap();
        assert_eq!(image.descriptor.id, 5);
        let ImageData::Bitmap { stride, palette, data, .. } = image.data else { panic!() };
        assert_eq!((stride, palette, data.len()), (8, PaletteRef::None, 16));
    }

    #[test]
    fn draw_stroke_with_dashes() {
        let mut w = Writer::new();
        base(&mut w);
        let path_at = w.len();
        w.u32(0); // path pointer
        w.u8(line_flags::STYLED).u8(2);
        let style_at = w.len();
        w.u32(0); // style pointer
        w.u8(1).u32(0x00ff_0000); // solid brush
        w.u16(ropd::OP_PUT).u16(0);
        let style = w.len() as u32;
        w.i32(3 << 4).i32(1 << 4);
        let path = w.len() as u32;
        w.u32(2); // segments
        w.u8(path_flags::BEGIN).u32(2).i32(0).i32(0).i32(5 << 4).i32(0);
        w.u8(path_flags::END).u32(1).i32(5 << 4).i32(5 << 4);
        w.patch_u32(path_at, path);
        w.patch_u32(style_at, style);
        let body = w.into_inner();

        let ServerMsg::Draw(draw) = ServerMsg::decode(310, &body).unwrap() else { panic!() };
        let DrawOp::Stroke { path, attr, brush, fore_mode, .. } = draw.op else { panic!() };
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].points, vec![PointFix { x: 0, y: 0 }, PointFix { x: 80, y: 0 }]);
        assert_eq!(path[1].flags, path_flags::END);
        assert_eq!(attr.style, vec![48, 16]);
        assert_eq!((brush, fore_mode), (Brush::Solid(0x00ff_0000), ropd::OP_PUT));
    }

    #[test]
    fn draw_text_with_glyphs() {
        let mut w = Writer::new();
        base(&mut w);
        let str_at = w.len();
        w.u32(0);
        w.i32(0).i32(0).i32(0).i32(0); // back_area: empty
        w.u8(1).u32(0xffffff).u8(0); // fore: solid, back: none
        w.u16(ropd::OP_PUT).u16(ropd::OP_PUT);
        let string = w.len() as u32;
        w.u16(2).u8(string_flags::RASTER_A4);
        w.i32(1).i32(9).i32(0).i32(-2).u16(3).u16(2).bytes(&[0x12, 0x30, 0x45, 0x60]);
        w.i32(5).i32(9).i32(0).i32(-1).u16(1).u16(1).bytes(&[0xf0]);
        w.patch_u32(str_at, string);
        let body = w.into_inner();

        let ServerMsg::Draw(draw) = ServerMsg::decode(311, &body).unwrap() else { panic!() };
        let DrawOp::Text { string, back_area, fore_brush, back_brush, .. } = draw.op else { panic!() };
        assert!(back_area.is_empty());
        assert_eq!((fore_brush, back_brush), (Brush::Solid(0xffffff), Brush::None));
        assert_eq!((string.bpp, string.glyphs.len()), (4, 2));
        assert_eq!(string.glyphs[0].data, &[0x12, 0x30, 0x45, 0x60]);
        assert_eq!(string.glyphs[1].render_pos, Point { x: 5, y: 9 });

        // A glyph array running past the message end is an error.
        assert!(ServerMsg::decode(311, &body[..body.len() - 1]).is_err());
    }

    #[test]
    fn draw_composite_with_mask_and_transform() {
        let mut w = Writer::new();
        base(&mut w);
        let flags = 3 | composite_flags::HAS_MASK | composite_flags::HAS_MASK_TRANSFORM | (1 << 14);
        w.u32(flags);
        let src_at = w.len();
        w.u32(0);
        let mask_at = w.len();
        w.u32(0);
        for v in [0x10000, 0, 5, 0, 0x10000, -7] {
            w.i32(v);
        }
        w.i16(-3).i16(4).i16(1).i16(2);
        let src = w.len() as u32;
        w.u64(1).u8(image_type::SURFACE).u8(0).u32(1).u32(1).u32(7);
        let mask = w.len() as u32;
        w.u64(2).u8(image_type::SURFACE).u8(0).u32(1).u32(1).u32(8);
        w.patch_u32(src_at, src);
        w.patch_u32(mask_at, mask);
        let body = w.into_inner();

        let ServerMsg::Draw(draw) = ServerMsg::decode(318, &body).unwrap() else { panic!() };
        let DrawOp::Composite { flags: f, src, mask, src_transform, mask_transform, src_origin, mask_origin } = draw.op
        else {
            panic!()
        };
        assert_eq!(f, flags);
        assert_eq!(src.data, ImageData::Surface(7));
        assert_eq!(mask.unwrap().data, ImageData::Surface(8));
        assert_eq!((src_transform, mask_transform), (None, Some([0x10000, 0, 5, 0, 0x10000, -7])));
        assert_eq!((src_origin, mask_origin), (Point { x: -3, y: 4 }, Point { x: 1, y: 2 }));
    }

    #[test]
    fn truncated_fill_is_error() {
        let mut w = Writer::new();
        base(&mut w);
        w.u8(1); // solid brush, color missing
        assert!(ServerMsg::decode(302, &w.into_inner()).is_err());
    }

    #[test]
    fn rect_ops() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 20, 20);
        assert_eq!(a.intersect(&b), Rect::new(5, 5, 10, 10));
        assert_eq!(a.union(&b), Rect::new(0, 0, 20, 20));
        assert!(Rect::new(3, 3, 3, 9).is_empty());
    }
}
