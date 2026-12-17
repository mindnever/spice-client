//! The display channel: surfaces, image decoding/caching, drawing commands
//! and MJPEG video streams.
//!
//! Messages are processed on a blocking worker thread because image decoding
//! and rasterisation are CPU bound.

mod canvas;
mod composite;
mod images;
mod stroke;
mod text;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use spice_codecs::{PixelFormat, Pixmap};
use spice_proto::caps::{Caps, display as cap};
use spice_proto::msg::display::{
    Brush, ClientMsg, Clip, DisplayBase, Draw, DrawOp, Head, Rect, ServerMsg, StreamCreate, SurfaceCreate, alpha_flags,
    composite_flags, ropd, surface_flags, surface_format, video_codec,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use canvas::{Paint, ropd_for};
pub(crate) use images::DisplayShared;
use images::{DrawError, ImageStore, Prepared};

use crate::channel::{self, Incoming};
use crate::link::LinkedChannel;
use crate::session::Shared;
use crate::{SessionEvent, SharedSurface};

/// Pixmap cache size we offer the server (in pixels).
const PIXMAP_CACHE_PIXELS: i64 = 80 * 1024 * 1024 / 4;
/// GLZ dictionary window we offer the server (in pixels).
const GLZ_WINDOW_PIXELS: i32 = 32 * 1024 * 1024 / 4;

/// The display capabilities we offer. `composite` adds the experimental
/// composite drawing and the A8 surfaces it needs.
pub(crate) fn channel_caps(composite: bool) -> Caps {
    let mut caps =
        vec![cap::SIZED_STREAM, cap::MONITORS_CONFIG, cap::LZ4_COMPRESSION, cap::MULTI_CODEC, cap::CODEC_MJPEG];
    if composite {
        caps.extend([cap::COMPOSITE, cap::A8_SURFACE]);
    }
    Caps::with(&caps)
}

pub(crate) async fn run(shared: Arc<Shared>, linked: LinkedChannel) {
    let id = linked.channel_id;
    let (tx, rx) = channel::spawn(linked, shared.shutdown.clone());
    tx.send(&ClientMsg::Init {
        pixmap_cache_id: 1,
        pixmap_cache_size: PIXMAP_CACHE_PIXELS,
        glz_dictionary_id: 1,
        glz_window_size: GLZ_WINDOW_PIXELS,
    });
    let worker = tokio::task::spawn_blocking(move || Display::new(id, shared).process(rx));
    let _ = worker.await;
    drop(tx);
}

#[cfg(test)]
mod tests {
    use spice_proto::msg::display::{
        GlyphString, LineAttr, PathSegment, Point, PointFix, QMask, Source, path_flags, string_flags,
    };

    use super::*;

    const W: u32 = 6;

    fn surface(fill: u32) -> Pixmap {
        Pixmap::from_data(W, 1, PixelFormat::Xrgb32, vec![fill; W as usize])
    }

    fn base(left: i32, right: i32) -> DisplayBase {
        DisplayBase { surface_id: 0, bbox: Rect::new(left, 0, right, 1), clip: Clip::None }
    }

    fn no_mask() -> QMask<'static> {
        QMask { invert: false, pos: Point::default(), bitmap: None }
    }

    fn rgb(p: &Pixmap) -> Vec<u32> {
        p.data.iter().map(|p| p & 0xff_ffff).collect()
    }

    fn draw(dst: &mut Pixmap, base: &DisplayBase, op: DrawOp<'_>, prepared: &Prepared) {
        render(dst, surface_format::XRGB32, base, &op, prepared).unwrap();
    }

    #[test]
    fn composite_is_only_offered_when_enabled() {
        let default = channel_caps(crate::Config::default().composite);
        assert!(!default.has(cap::COMPOSITE) && !default.has(cap::A8_SURFACE));
        let enabled = channel_caps(true);
        assert!(enabled.has(cap::COMPOSITE) && enabled.has(cap::A8_SURFACE) && enabled.has(cap::SIZED_STREAM));
    }

    #[test]
    fn opaque_combines_the_brush_with_the_source() {
        let mut dst = surface(0);
        let src = Arc::new(Pixmap::from_data(1, 1, PixelFormat::Xrgb32, vec![0x12_3456]));
        let prepared = Prepared { src: Some((src, Rect::new(0, 0, 1, 1))), ..Prepared::default() };
        let op = |rop| DrawOp::Opaque {
            src: Source { image: None, area: Rect::new(0, 0, 1, 1) },
            brush: Brush::Solid(0x00_ff00),
            rop,
            scale_mode: 0,
            mask: no_mask(),
        };
        draw(&mut dst, &base(0, 1), op(ropd::OP_AND), &prepared);
        assert_eq!(rgb(&dst)[0], 0x00_3400);
        // INVERS_SRC inverts the second operand of the brush pass: the copied source.
        draw(&mut dst, &base(1, 2), op(ropd::OP_AND | ropd::INVERS_SRC), &prepared);
        assert_eq!(rgb(&dst)[1], 0x00_cb00);
    }

    #[test]
    fn patterns_are_anchored_at_their_surface_position() {
        let mut dst = surface(0);
        let tile = Arc::new(Pixmap::from_data(2, 1, PixelFormat::Xrgb32, vec![0xa, 0xb]));
        let prepared = Prepared { brush: Some(tile.clone()), ..Prepared::default() };
        let brush = Brush::Pattern { image: dummy_image(), pos: Point { x: 1, y: 0 } };
        draw(&mut dst, &base(2, 5), DrawOp::Fill { brush, rop: ropd::OP_PUT, mask: no_mask() }, &prepared);
        assert_eq!(rgb(&dst), [0, 0, 0xb, 0xa, 0xb, 0]);
    }

    fn dummy_image() -> spice_proto::msg::display::Image<'static> {
        spice_proto::msg::display::Image {
            descriptor: spice_proto::msg::display::ImageDescriptor {
                id: 0,
                image_type: 0,
                flags: 0,
                width: 1,
                height: 1,
            },
            data: spice_proto::msg::display::ImageData::FromCache,
        }
    }

    #[test]
    fn inverted_masks_only_cover_the_mask_image() {
        let mut dst = surface(0);
        let mask = canvas::Mask { width: 1, height: 1, bits: vec![false], pos: Point::default(), invert: true };
        let prepared = Prepared { mask: Some(mask), ..Prepared::default() };
        draw(&mut dst, &base(0, 2), DrawOp::Whiteness { mask: no_mask() }, &prepared);
        assert_eq!(rgb(&dst)[..2], [0xff_ffff, 0]);
    }

    #[test]
    fn a_missing_brush_counts_as_black() {
        let mut dst = surface(0x12_3456);
        let fill = |rop| DrawOp::Fill { brush: Brush::None, rop, mask: no_mask() };
        draw(&mut dst, &base(0, 1), fill(ropd::OP_PUT), &Prepared::default());
        draw(&mut dst, &base(1, 2), fill(ropd::OP_PUT | ropd::INVERS_RES), &Prepared::default());
        assert_eq!(rgb(&dst)[..3], [0, 0xff_ffff, 0x12_3456]);
    }

    #[test]
    fn rop3_combines_pattern_source_and_destination() {
        let mut dst = surface(0x00_ffff);
        let src = Arc::new(Pixmap::from_data(1, 1, PixelFormat::Xrgb32, vec![0x12_3456]));
        let prepared = Prepared { src: Some((src, Rect::new(0, 0, 1, 1))), ..Prepared::default() };
        let rop3 = |code| DrawOp::Rop3 {
            src: Source { image: None, area: Rect::new(0, 0, 1, 1) },
            brush: Brush::Solid(0xff_00ff),
            rop3: code,
            scale_mode: 0,
            mask: no_mask(),
        };
        draw(&mut dst, &base(0, 1), rop3(0x5a), &prepared); // PATINVERT: P ^ D
        draw(&mut dst, &base(1, 2), rop3(0xcc), &prepared); // SRCCOPY
        draw(&mut dst, &base(2, 3), rop3(0xb8), &prepared); // (D ^ P) & S ^ P
        assert_eq!(rgb(&dst)[..3], [0xff_ff00, 0x12_3456, (((0x00_ffff ^ 0xff_00ff) & 0x12_3456) ^ 0xff_00ff)]);
        assert_eq!(dst.data[0] >> 24, 0xff);
    }

    #[test]
    fn a8_surfaces_keep_only_alpha() {
        let mut dst = Pixmap::from_data(2, 1, PixelFormat::A8, vec![0; 2]);
        let fill = DrawOp::Fill { brush: Brush::Solid(0x1234_5680), rop: ropd::OP_PUT, mask: no_mask() };
        render(&mut dst, surface_format::A8, &base(0, 1), &fill, &Prepared::default()).unwrap();
        assert_eq!(dst.data, [0x8000_0000, 0]);
    }

    #[test]
    fn stroke_draws_the_path_with_its_raster_operation() {
        let mut dst = surface(0x00_00ff);
        let fix = |x: i32| PointFix { x: x << 4, y: 0 };
        let op = DrawOp::Stroke {
            path: vec![PathSegment { flags: path_flags::BEGIN | path_flags::END, points: vec![fix(1), fix(4)] }],
            attr: LineAttr::default(),
            brush: Brush::Solid(0xff_0000),
            fore_mode: ropd::OP_XOR,
            back_mode: 0,
        };
        let mut b = base(0, W as i32);
        b.clip = Clip::Rects(vec![Rect::new(0, 0, 3, 1)]);
        draw(&mut dst, &b, op, &Prepared::default());
        assert_eq!(rgb(&dst), [0xff, 0xff_00ff, 0xff_00ff, 0xff, 0xff, 0xff]);
    }

    #[test]
    fn text_fills_the_background_then_draws_glyphs() {
        let mut dst = surface(0);
        let bits = [0b0100_0000];
        let glyph = spice_proto::msg::display::Glyph {
            render_pos: Point { x: 1, y: 1 },
            glyph_origin: Point { x: 0, y: -1 },
            width: 3,
            height: 1,
            data: &bits,
        };
        let op = DrawOp::Text {
            string: GlyphString { flags: string_flags::RASTER_A1, bpp: 1, glyphs: vec![glyph] },
            back_area: Rect::new(0, 0, 4, 1),
            fore_brush: Brush::Solid(0xff_ffff),
            back_brush: Brush::Solid(0x00_00ff),
            fore_mode: ropd::OP_PUT,
            back_mode: ropd::OP_PUT,
        };
        draw(&mut dst, &base(0, 5), op, &Prepared::default());
        assert_eq!(rgb(&dst), [0xff, 0xff, 0xff_ffff, 0xff, 0, 0]);
    }

    #[test]
    fn composite_reads_through_layers_and_clips() {
        let mut dst = surface(0x00_00ff);
        let layer = |pixmap: Pixmap| images::Layer {
            size: (pixmap.width, pixmap.height),
            pixmap: Arc::new(pixmap),
            offset: Point::default(),
        };
        let src = layer(Pixmap::from_data(1, 1, PixelFormat::Argb32, vec![0x8080_0000]));
        // A crop of a 6-wide A8 surface holding its pixels 2 and 3.
        let mut mask = layer(Pixmap::from_data(2, 1, PixelFormat::A8, vec![0xff00_0000, 0x8000_0000]));
        mask.offset = Point { x: 2, y: 0 };
        mask.size = (W, 1);
        let prepared = Prepared { composite_src: Some(src), composite_mask: Some(mask), ..Prepared::default() };
        let flags = 3 | composite_flags::HAS_MASK | (1 << composite_flags::SRC_REPEAT_SHIFT);
        let op = DrawOp::Composite {
            flags,
            src: dummy_image(),
            mask: Some(dummy_image()),
            src_transform: None,
            mask_transform: None,
            src_origin: Point::default(),
            mask_origin: Point { x: 1, y: 0 },
        };
        draw(&mut dst, &base(1, 4), op, &prepared);
        assert_eq!(rgb(&dst), [0xff, 0xff, 0x80_007f, 0x40_00bf, 0xff, 0xff]);

        let unsupported = DrawOp::Composite {
            flags: 0x10,
            src: dummy_image(),
            mask: None,
            src_transform: None,
            mask_transform: None,
            src_origin: Point::default(),
            mask_origin: Point::default(),
        };
        let r = render(&mut dst, surface_format::XRGB32, &base(0, 1), &unsupported, &Prepared::default());
        assert!(matches!(r, Err(DrawError::CompositeOp(0x10))));
    }

    #[test]
    fn sixteen_bit_colours() {
        assert_eq!(rgb16_to_32(0x7fff, surface_format::RGB555), 0xffffff);
        assert_eq!(rgb16_to_32(0x03e0, surface_format::RGB555), 0x00ff00);
        assert_eq!(rgb16_to_32(0x07e0, surface_format::RGB565), 0x00ff00);
        assert_eq!(rgb16_to_32(0xf800, surface_format::RGB565), 0xff0000);
    }
}

#[derive(Debug)]
struct Surface {
    pixmap: SharedSurface,
    primary: bool,
    /// 16-bit surfaces receive brush colours in 16-bit form.
    format: u32,
}

#[derive(Debug)]
struct Stream {
    surface_id: u32,
    dest: Rect,
    clip: Clip,
    top_down: bool,
}

struct Display {
    id: u8,
    shared: Arc<Shared>,
    surfaces: HashMap<u32, Surface>,
    images: ImageStore,
    streams: HashMap<u32, Stream>,
    /// Pending damage on the primary surface.
    damage: Rect,
    warned: HashSet<String>,
}

impl Display {
    fn new(id: u8, shared: Arc<Shared>) -> Self {
        let images = ImageStore::new(shared.display.clone());
        Self {
            id,
            shared,
            surfaces: HashMap::new(),
            images,
            streams: HashMap::new(),
            damage: Rect::default(),
            warned: HashSet::new(),
        }
    }

    fn process(mut self, mut rx: mpsc::Receiver<Incoming>) {
        while let Some(msg) = rx.blocking_recv() {
            match ServerMsg::decode(msg.msg_type, &msg.body) {
                Ok(m) => {
                    if let Err(e) = self.handle(m) {
                        self.warn_once(e.to_string());
                    }
                }
                Err(e) => warn!(msg_type = msg.msg_type, "malformed display message: {e}"),
            }
            // Repaint once the burst of queued updates has been applied.
            if rx.is_empty() {
                self.flush_damage();
            }
        }
        debug!("display channel closed");
    }

    fn warn_once(&mut self, message: String) {
        if self.warned.len() < 256 && self.warned.insert(message.clone()) {
            warn!("{message}");
        } else {
            debug!("{message}");
        }
    }

    fn handle(&mut self, msg: ServerMsg<'_>) -> Result<(), DrawError> {
        match msg {
            ServerMsg::SurfaceCreate(sc) => self.create_surface(sc),
            ServerMsg::SurfaceDestroy(id) => {
                if let Some(s) = self.surfaces.remove(&id)
                    && s.primary
                {
                    self.damage = Rect::default();
                    self.shared.emit(SessionEvent::PrimaryDestroyed { display: self.id });
                }
            }
            ServerMsg::Draw(draw) => self.draw(*draw)?,
            ServerMsg::Mark => self.flush_damage(),
            ServerMsg::Reset => {
                self.images.clear_palettes();
                self.streams.clear();
            }
            ServerMsg::InvalList(ids) => self.images.remove(&ids),
            ServerMsg::InvalAllPixmaps => self.images.clear_pixmaps(),
            ServerMsg::InvalPalette(id) => self.images.remove_palette(id),
            ServerMsg::InvalAllPalettes => self.images.clear_palettes(),
            ServerMsg::StreamCreate(sc) => self.create_stream(sc),
            ServerMsg::StreamData { id, data, dest, .. } => self.stream_frame(id, data, dest)?,
            ServerMsg::StreamClip { id, clip } => {
                if let Some(s) = self.streams.get_mut(&id) {
                    s.clip = clip;
                }
            }
            ServerMsg::StreamDestroy(id) => {
                self.streams.remove(&id);
            }
            ServerMsg::StreamDestroyAll => self.streams.clear(),
            ServerMsg::MonitorsConfig { heads, max_allowed } => {
                debug!(max_allowed, heads = heads.len(), "monitors config");
                self.monitors_config(&heads);
            }
            ServerMsg::Mode => {}
            ServerMsg::Other(ty) => debug!(ty, "ignoring display message"),
        }
        Ok(())
    }

    fn create_surface(&mut self, sc: SurfaceCreate) {
        let format = match sc.format {
            surface_format::ARGB32 => PixelFormat::Argb32,
            surface_format::A8 => PixelFormat::A8,
            _ => PixelFormat::Xrgb32,
        };
        if sc.width == 0 || sc.height == 0 || u64::from(sc.width) * u64::from(sc.height) > 1 << 27 {
            warn!(sc.width, sc.height, "refusing to create surface");
            return;
        }
        let pixmap = Arc::new(Mutex::new(Pixmap::new(sc.width, sc.height, format)));
        let primary = sc.flags & surface_flags::PRIMARY != 0;
        if primary {
            info!(display = self.id, width = sc.width, height = sc.height, "primary surface");
            self.damage = Rect::default();
            self.shared.emit(SessionEvent::PrimarySurface { display: self.id, surface: pixmap.clone() });
        }
        self.surfaces.insert(sc.surface_id, Surface { pixmap, primary, format: sc.format });
    }

    /// Reports the visible area of the primary surface. This viewer shows one
    /// monitor per display channel: the first enabled head on the primary.
    fn monitors_config(&mut self, heads: &[Head]) {
        for h in heads {
            debug!(id = h.monitor_id, w = h.width, h = h.height, x = h.x, y = h.y, "monitor");
        }
        let Some((&primary_id, primary)) = self.surfaces.iter().find(|(_, s)| s.primary) else { return };
        let (sw, sh) = {
            let p = primary.pixmap.lock().expect("surface lock");
            (p.width as i32, p.height as i32)
        };
        let Some(head) = heads.iter().find(|h| h.surface_id == primary_id && h.width > 0 && h.height > 0) else {
            return;
        };
        let rect = Rect::new(head.x as i32, head.y as i32, (head.x + head.width) as i32, (head.y + head.height) as i32)
            .intersect(&Rect::new(0, 0, sw, sh));
        if !rect.is_empty() {
            self.shared.emit(SessionEvent::DisplayArea { display: self.id, rect });
        }
    }

    fn surface(&self, id: u32) -> Result<&Surface, DrawError> {
        self.surfaces.get(&id).ok_or(DrawError::MissingSurface(id))
    }

    fn add_damage(&mut self, surface_id: u32, rect: Rect) {
        if self.surfaces.get(&surface_id).is_some_and(|s| s.primary) {
            self.damage = self.damage.union(&rect);
        }
    }

    fn flush_damage(&mut self) {
        if !self.damage.is_empty() {
            let rect = std::mem::take(&mut self.damage);
            self.shared.emit(SessionEvent::Invalidate { display: self.id, rect });
        }
    }

    fn draw(&mut self, draw: Draw<'_>) -> Result<(), DrawError> {
        let Draw { base, op } = draw;
        // Decode every referenced image first, even if nothing ends up being
        // drawn: caching and the GLZ dictionary depend on it.
        let surfaces = &self.surfaces;
        let bbox = &base.bbox;
        let bbox_size = (bbox.right.saturating_sub(bbox.left), bbox.bottom.saturating_sub(bbox.top));
        let prepared = self.images.prepare(&op, bbox_size, |id| surfaces.get(&id).map(|s| s.pixmap.clone()))?;
        let surface = self.surface(base.surface_id)?;
        let format = surface.format;
        let pixmap = surface.pixmap.clone();
        let result = render(&mut pixmap.lock().expect("surface lock"), format, &base, &op, &prepared);
        self.add_damage(base.surface_id, base.bbox);
        result
    }

    fn create_stream(&mut self, sc: StreamCreate) {
        if sc.codec_type != video_codec::MJPEG {
            self.warn_once(format!("unsupported video codec {}", sc.codec_type));
            return;
        }
        debug!(id = sc.id, w = sc.src_width, h = sc.src_height, "stream created");
        let stream = Stream { surface_id: sc.surface_id, dest: sc.dest, clip: sc.clip, top_down: sc.top_down };
        self.streams.insert(sc.id, stream);
    }

    fn stream_frame(&mut self, id: u32, data: &[u8], dest: Option<(u32, u32, Rect)>) -> Result<(), DrawError> {
        let Some(stream) = self.streams.get_mut(&id) else { return Ok(()) };
        if let Some((_, _, rect)) = dest {
            stream.dest = rect;
        }
        let mut frame = spice_codecs::decode_jpeg(data)?;
        if !stream.top_down {
            frame.flip_vertical();
        }
        let (surface_id, dest, clip) = (stream.surface_id, stream.dest, stream.clip.clone());
        let pixmap = self.surface(surface_id)?.pixmap.clone();
        let mut dst = pixmap.lock().expect("surface lock");
        let src_area = Rect::new(0, 0, frame.width as i32, frame.height as i32);
        for area in canvas::clip_rects(&dest, &clip, dst.width, dst.height) {
            canvas::copy(&mut dst, &area, &dest, &frame, &src_area, ropd::OP_PUT, None);
        }
        drop(dst);
        self.add_damage(surface_id, dest);
        Ok(())
    }
}

/// Draws one command onto `dst`, a surface of SPICE format `format`.
fn render(
    dst: &mut Pixmap,
    format: u32,
    base: &DisplayBase,
    op: &DrawOp<'_>,
    prepared: &Prepared,
) -> Result<(), DrawError> {
    // Brush colours come in the surface's own format.
    let color = |c: u32| match format {
        surface_format::RGB555 | surface_format::RGB565 => rgb16_to_32(c, format),
        surface_format::A8 => (c & 0xff) << 24,
        _ => c,
    };
    let paint = |brush: &Brush<'_>, image| resolve_brush(brush, image, color);
    let rects = canvas::clip_rects(&base.bbox, &base.clip, dst.width, dst.height);
    let bbox = &base.bbox;
    let mask = prepared.mask.as_ref();
    let src = prepared.src.as_ref().map(|(p, r)| (p.as_ref(), r));

    match op {
        DrawOp::Stroke { path, attr, brush, fore_mode, .. } => {
            let lines = stroke::polylines(path).ok_or(DrawError::Unsupported("stroke path with too many points"))?;
            let paint = paint(brush, prepared.brush.as_ref());
            let desc = ropd_for(*fore_mode, ropd::INVERS_BRUSH, ropd::INVERS_DEST);
            let mut dash = stroke::Dash::new(attr);
            let (w, store_format) = (dst.width as usize, dst.format);
            for area in &rects {
                for line in &lines {
                    stroke::polyline(line, area, dash.as_mut(), &mut |x, y| {
                        let d = &mut dst.data[y as usize * w + x as usize];
                        *d = canvas::store(store_format, canvas::rop(desc, paint.at(x, y), *d));
                    });
                }
            }
            return Ok(());
        }
        DrawOp::Text { string, back_area, fore_brush, back_brush, fore_mode, .. } => {
            if !back_area.is_empty() {
                // The reference only draws backgrounds under opaque text.
                if *fore_mode != ropd::OP_PUT {
                    return Err(DrawError::Unsupported("text background with a raster operation"));
                }
                let back = paint(back_brush, prepared.back_brush.as_ref());
                for area in &rects {
                    let area = area.intersect(back_area);
                    if !area.is_empty() {
                        canvas::fill_paint(dst, &area, bbox, back, ropd::OP_PUT, None);
                    }
                }
            }
            if string.bpp == 0 {
                return Err(DrawError::Unsupported("vector glyphs"));
            }
            if matches!(fore_brush, Brush::None) {
                return Ok(());
            }
            let fore = match paint(fore_brush, prepared.brush.as_ref()) {
                Paint::Solid(c) => Paint::Solid(c | 0xff00_0000),
                tile => tile,
            };
            let limit = bbox.intersect(&Rect::new(0, 0, dst.width as i32, dst.height as i32));
            if let Some(coverage) = text::Coverage::new(string, &limit) {
                for area in &rects {
                    text::draw(dst, area, &coverage, fore);
                }
            }
            return Ok(());
        }
        DrawOp::Composite { flags, src_transform, mask_transform, src_origin, mask_origin, .. } => {
            let op = (flags & composite_flags::OP_MASK) as u8;
            if !composite::supported(op) {
                return Err(DrawError::CompositeOp(op));
            }
            fn picture(
                layer: &images::Layer,
                opaque: bool,
                transform: Option<spice_proto::msg::display::Transform>,
                filter: u32,
                repeat: u32,
                origin: spice_proto::msg::display::Point,
            ) -> composite::Picture<'_> {
                composite::Picture {
                    image: &layer.pixmap,
                    offset: layer.offset,
                    size: layer.size,
                    format: if opaque { PixelFormat::Xrgb32 } else { layer.pixmap.format },
                    transform,
                    filter,
                    repeat,
                    origin,
                }
            }
            let field = |shift: u32, bits: u32| (flags >> shift) & ((1 << bits) - 1);
            let src_layer = prepared.composite_src.as_ref().expect("composite source decoded");
            let src = picture(
                src_layer,
                flags & composite_flags::SOURCE_OPAQUE != 0,
                *src_transform,
                field(composite_flags::SRC_FILTER_SHIFT, 3),
                field(composite_flags::SRC_REPEAT_SHIFT, 2),
                *src_origin,
            );
            let mask = prepared.composite_mask.as_ref().map(|layer| composite::Mask {
                picture: picture(
                    layer,
                    flags & composite_flags::MASK_OPAQUE != 0,
                    *mask_transform,
                    field(composite_flags::MASK_FILTER_SHIFT, 3),
                    field(composite_flags::MASK_REPEAT_SHIFT, 2),
                    *mask_origin,
                ),
                component_alpha: flags & composite_flags::COMPONENT_ALPHA != 0,
            });
            let dest_opaque = flags & composite_flags::DEST_OPAQUE != 0;
            for area in &rects {
                composite::draw(dst, area, bbox, op, &src, mask.as_ref(), dest_opaque);
            }
            return Ok(());
        }
        _ => {}
    }

    for area in &rects {
        match op {
            DrawOp::Fill { brush, rop, .. } => {
                let desc = ropd_for(*rop, ropd::INVERS_BRUSH, ropd::INVERS_DEST);
                canvas::fill_paint(dst, area, bbox, paint(brush, prepared.brush.as_ref()), desc, mask);
            }
            DrawOp::Copy { rop, .. } | DrawOp::Blend { rop, .. } => {
                if let Some((src, src_area)) = src {
                    let desc = ropd_for(*rop, ropd::INVERS_SRC, ropd::INVERS_DEST);
                    canvas::copy(dst, area, bbox, src, src_area, desc, mask);
                }
            }
            DrawOp::Opaque { rop, brush, .. } => {
                // The source is copied, then the brush is combined with it.
                if let Some((src, src_area)) = src {
                    canvas::copy(dst, area, bbox, src, src_area, ropd::OP_PUT, mask);
                }
                let desc = ropd_for(*rop, ropd::INVERS_BRUSH, ropd::INVERS_SRC);
                canvas::fill_paint(dst, area, bbox, paint(brush, prepared.brush.as_ref()), desc, mask);
            }
            DrawOp::Rop3 { rop3, brush, .. } => {
                canvas::draw_rop3(dst, area, bbox, src, paint(brush, prepared.brush.as_ref()), *rop3, mask);
            }
            DrawOp::Blackness { .. } => canvas::fill(dst, area, bbox, 0, ropd::OP_PUT, mask),
            DrawOp::Whiteness { .. } => canvas::fill(dst, area, bbox, u32::MAX, ropd::OP_PUT, mask),
            DrawOp::Invers { .. } => canvas::fill(dst, area, bbox, 0, ropd::OP_INVERS, mask),
            DrawOp::Transparent { src_color, .. } => {
                if let Some((src, src_area)) = src {
                    canvas::transparent(dst, area, bbox, src, src_area, color(*src_color));
                }
            }
            DrawOp::AlphaBlend { flags, alpha, .. } => {
                if let Some((src, src_area)) = src {
                    let has_alpha =
                        flags & alpha_flags::SRC_SURFACE_HAS_ALPHA != 0 || src.format != PixelFormat::Xrgb32;
                    canvas::alpha_blend(dst, area, bbox, src, src_area, *alpha, has_alpha);
                }
            }
            DrawOp::CopyBits { src_pos } => canvas::copy_bits(dst, area, bbox, *src_pos),
            DrawOp::Stroke { .. } | DrawOp::Text { .. } | DrawOp::Composite { .. } => unreachable!("drawn above"),
        }
    }
    Ok(())
}

/// A brush ready for drawing; `color` converts colours from the surface format.
fn resolve_brush<'a>(brush: &Brush<'_>, image: Option<&'a Arc<Pixmap>>, color: impl Fn(u32) -> u32) -> Paint<'a> {
    match brush {
        Brush::Solid(c) => Paint::Solid(color(*c)),
        Brush::Pattern { pos, .. } => Paint::Tile { image: image.expect("pattern decoded"), origin: *pos },
        // A missing brush still takes part in the raster operation, as black.
        Brush::None => Paint::Solid(0),
    }
}

/// Converts a 16-bit (555 or 565) colour to xRGB.
fn rgb16_to_32(c: u32, format: u32) -> u32 {
    let five = |v: u32| (v << 3) | (v >> 2);
    let (r, g, b) = if format == surface_format::RGB565 {
        let g = (c >> 5) & 0x3f;
        (five((c >> 11) & 0x1f), (g << 2) | (g >> 4), five(c & 0x1f))
    } else {
        (five((c >> 10) & 0x1f), five((c >> 5) & 0x1f), five(c & 0x1f))
    };
    (r << 16) | (g << 8) | b
}
