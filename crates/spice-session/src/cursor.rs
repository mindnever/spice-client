//! The cursor channel: decodes guest cursor shapes for the UI.

use std::collections::HashMap;
use std::sync::Arc;

use spice_proto::msg::cursor::{Cursor, CursorHeader, CursorType, ServerMsg, flags};
use tracing::{debug, warn};

use crate::channel;
use crate::link::LinkedChannel;
use crate::session::Shared;
use crate::{CursorShape, SessionEvent};

pub(crate) async fn run(shared: Arc<Shared>, linked: LinkedChannel) {
    let (_tx, mut rx) = channel::spawn(linked, shared.shutdown.clone());
    let mut cache: HashMap<u64, Arc<CursorShape>> = HashMap::new();
    while let Some(msg) = rx.recv().await {
        let msg = match ServerMsg::decode(msg.msg_type, &msg.body) {
            Ok(m) => m,
            Err(e) => {
                warn!("malformed cursor message: {e}");
                continue;
            }
        };
        match msg {
            ServerMsg::Init { x, y, visible, cursor } | ServerMsg::Set { x, y, visible, cursor } => {
                let shape = resolve(&mut cache, &cursor);
                shared.emit(SessionEvent::Cursor(if visible { shape } else { None }));
                shared.emit(SessionEvent::CursorPosition { x: x.into(), y: y.into() });
            }
            ServerMsg::Move { x, y } => shared.emit(SessionEvent::CursorPosition { x: x.into(), y: y.into() }),
            ServerMsg::Hide => shared.emit(SessionEvent::Cursor(None)),
            ServerMsg::Reset | ServerMsg::InvalAll => cache.clear(),
            ServerMsg::InvalOne(id) => {
                cache.remove(&id);
            }
            ServerMsg::Trail => {}
            ServerMsg::Other(ty) => debug!(ty, "ignoring cursor message"),
        }
    }
}

fn resolve(cache: &mut HashMap<u64, Arc<CursorShape>>, cursor: &Cursor<'_>) -> Option<Arc<CursorShape>> {
    let header = cursor.header?;
    if cursor.flags & flags::FROM_CACHE != 0 {
        let cached = cache.get(&header.unique).cloned();
        if cached.is_none() {
            warn!(id = header.unique, "cursor not in cache");
        }
        return cached;
    }
    let shape = match decode(&header, cursor.data) {
        Some(s) => Arc::new(s),
        None => {
            warn!(kind = ?header.cursor_type, "unsupported or malformed cursor");
            return None;
        }
    };
    if cursor.flags & flags::CACHE_ME != 0 {
        cache.insert(header.unique, shape.clone());
    }
    Some(shape)
}

/// Converts a SPICE cursor to straight-alpha RGBA.
pub(crate) fn decode(h: &CursorHeader, data: &[u8]) -> Option<CursorShape> {
    let (w, hgt) = (usize::from(h.width), usize::from(h.height));
    if w == 0 || hgt == 0 || w > 512 || hgt > 512 {
        return None;
    }
    let n = w * hgt;
    let mask_bpl = w.div_ceil(8);
    let mask_bit = |mask: &[u8], i: usize| mask[(i / w) * mask_bpl + (i % w) / 8] & (0x80 >> (i % w % 8)) != 0;
    // Pixels drawn with "invert" (mask set, colour white) cannot be expressed
    // in RGBA; render them as a dark translucent checker, like spice-gtk.
    let invert = |i: usize| if ((i % w) ^ (i / w)) & 1 != 0 { 0xc030_3030 } else { 0x3050_5050 };

    let argb: Vec<u32> = match h.cursor_type {
        CursorType::Alpha => {
            let px = data.get(..n * 4)?;
            px.as_chunks::<4>().0.iter().map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]])).collect()
        }
        CursorType::Color32 => {
            let px = data.get(..n * 4)?;
            let mask = data.get(n * 4..n * 4 + mask_bpl * hgt)?;
            (0..n)
                .map(|i| {
                    let c = u32::from_le_bytes([px[i * 4], px[i * 4 + 1], px[i * 4 + 2], 0]);
                    match (mask_bit(mask, i), c) {
                        (true, 0x00ff_ffff) => invert(i),
                        (true, _) => c,
                        (false, _) => c | 0xff00_0000,
                    }
                })
                .collect()
        }
        CursorType::Mono => {
            let and = data.get(..mask_bpl * hgt)?;
            let xor = data.get(mask_bpl * hgt..2 * mask_bpl * hgt)?;
            (0..n)
                .map(|i| match (mask_bit(and, i), mask_bit(xor, i)) {
                    (false, false) => 0xff00_0000,
                    (false, true) => 0xffff_ffff,
                    (true, false) => 0,
                    (true, true) => invert(i),
                })
                .collect()
        }
        _ => return None,
    };

    // ARGB (0xAARRGGBB) -> RGBA bytes.
    let rgba = argb.iter().flat_map(|&p| [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]).collect();
    Some(CursorShape {
        width: h.width,
        height: h.height,
        hot_x: h.hot_spot_x.min(h.width),
        hot_y: h.hot_spot_y.min(h.height),
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(cursor_type: CursorType, w: u16, h: u16) -> CursorHeader {
        CursorHeader { unique: 1, cursor_type, width: w, height: h, hot_spot_x: 0, hot_spot_y: 0 }
    }

    #[test]
    fn mono_cursor() {
        // 2x1: pixel 0 black (and=0,xor=0), pixel 1 transparent (and=1,xor=0)
        let data = [0b0100_0000, 0b0000_0000];
        let c = decode(&header(CursorType::Mono, 2, 1), &data).unwrap();
        assert_eq!(c.rgba, vec![0, 0, 0, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn color32_cursor_mask() {
        let mut data = vec![0x10, 0x20, 0x30, 0, 0x10, 0x20, 0x30, 0];
        data.push(0b0100_0000); // pixel 1 masked out
        let c = decode(&header(CursorType::Color32, 2, 1), &data).unwrap();
        assert_eq!(&c.rgba[..4], &[0x30, 0x20, 0x10, 255]);
        assert_eq!(c.rgba[7], 0);
        assert!(decode(&header(CursorType::Color32, 2, 1), &data[..8]).is_none());
    }
}
