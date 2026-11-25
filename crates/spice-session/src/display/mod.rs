//! The display channel: surfaces, image decoding/caching, drawing commands
//! and MJPEG video streams.
//!
//! Messages are processed on a blocking worker thread because image decoding
//! and rasterisation are CPU bound.

mod canvas;
mod images;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use spice_codecs::{PixelFormat, Pixmap};
use spice_proto::caps::{Caps, display as cap};
use spice_proto::msg::display::{
    Brush, ClientMsg, Clip, Draw, DrawOp, Head, Rect, ServerMsg, StreamCreate, SurfaceCreate, alpha_flags, ropd,
    surface_flags, surface_format, video_codec,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub(crate) use images::DisplayShared;
use images::{DrawError, ImageStore};

use crate::channel::{self, Incoming};
use crate::link::LinkedChannel;
use crate::session::Shared;
use crate::{SessionEvent, SharedSurface};

/// Pixmap cache size we offer the server (in pixels).
const PIXMAP_CACHE_PIXELS: i64 = 80 * 1024 * 1024 / 4;
/// GLZ dictionary window we offer the server (in pixels).
const GLZ_WINDOW_PIXELS: i32 = 32 * 1024 * 1024 / 4;

pub(crate) fn channel_caps() -> Caps {
    Caps::with(&[cap::SIZED_STREAM, cap::MONITORS_CONFIG, cap::LZ4_COMPRESSION, cap::MULTI_CODEC, cap::CODEC_MJPEG])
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
    use super::*;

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
        let format = if sc.format == surface_format::ARGB32 { PixelFormat::Argb32 } else { PixelFormat::Xrgb32 };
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
        let prepared = self.images.prepare(&op, |id| surfaces.get(&id).map(|s| s.pixmap.clone()))?;
        let surface = self.surface(base.surface_id)?;
        let is16 = matches!(surface.format, surface_format::RGB555 | surface_format::RGB565);
        let color = |c: u32| if is16 { rgb16_to_32(c, surface.format) } else { c };
        let pixmap = surface.pixmap.clone();
        let mut dst = pixmap.lock().expect("surface lock");
        let rects = canvas::clip_rects(&base.bbox, &base.clip, dst.width, dst.height);
        let bbox = &base.bbox;
        let mask = prepared.mask.as_ref();

        for area in &rects {
            match &op {
                DrawOp::Fill { brush, rop, .. } => match brush {
                    Brush::Solid(c) => canvas::fill(&mut dst, area, bbox, color(*c), *rop, mask),
                    Brush::Pattern { pos, .. } => {
                        let pattern = prepared.brush.as_deref().expect("pattern decoded");
                        let origin = spice_proto::msg::display::Point { x: bbox.left - pos.x, y: bbox.top - pos.y };
                        canvas::fill_pattern(&mut dst, area, bbox, pattern, origin, *rop, mask);
                    }
                    Brush::None => {}
                },
                DrawOp::Copy { rop, .. } | DrawOp::Blend { rop, .. } | DrawOp::Opaque { rop, .. } => {
                    if let Some((src, src_area)) = &prepared.src {
                        canvas::copy(&mut dst, area, bbox, src, src_area, *rop, mask);
                    }
                }
                DrawOp::Blackness { .. } => canvas::fill(&mut dst, area, bbox, 0, ropd::OP_PUT, mask),
                DrawOp::Whiteness { .. } => canvas::fill(&mut dst, area, bbox, 0xff_ffff, ropd::OP_PUT, mask),
                DrawOp::Invers { .. } => canvas::fill(&mut dst, area, bbox, 0, ropd::OP_INVERS, mask),
                DrawOp::Transparent { src_color, .. } => {
                    if let Some((src, src_area)) = &prepared.src {
                        canvas::transparent(&mut dst, area, bbox, src, src_area, color(*src_color));
                    }
                }
                DrawOp::AlphaBlend { flags, alpha, .. } => {
                    if let Some((src, src_area)) = &prepared.src {
                        let has_alpha =
                            flags & alpha_flags::SRC_SURFACE_HAS_ALPHA != 0 || src.format == PixelFormat::Argb32;
                        canvas::alpha_blend(&mut dst, area, bbox, src, src_area, *alpha, has_alpha);
                    }
                }
                DrawOp::CopyBits { src_pos } => canvas::copy_bits(&mut dst, area, bbox, *src_pos),
                DrawOp::Rop3 { .. } => return Err(DrawError::Unsupported("rop3 drawing")),
                DrawOp::Unsupported(what) => return Err(DrawError::Unsupported(what)),
            }
        }
        drop(dst);
        if let DrawOp::Opaque { rop, .. } = op
            && rop != ropd::OP_PUT
        {
            self.warn_once(format!("opaque drawing with rop {rop:#x} approximated as copy"));
        }
        self.add_damage(base.surface_id, *bbox);
        Ok(())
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
