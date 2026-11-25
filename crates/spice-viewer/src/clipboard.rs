//! Syncing the local clipboard (text and images) with the guest.
//!
//! Reading and writing the clipboard can be slow (a screenshot on the
//! clipboard means decoding and PNG-encoding millions of pixels), so all of
//! it runs on blocking worker threads, never on the UI thread.

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use spice_session::{ClipboardContent, SessionHandle};
use tokio::runtime::Handle;
use tracing::{debug, warn};

/// An RGBA image as the platform clipboard exchanges it.
struct Rgba {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ClipboardSync {
    runtime: Handle,
    /// Fingerprint of the content last exchanged with the guest (either
    /// direction), so we neither re-offer unchanged content nor echo back
    /// what the guest just gave us.
    last: Arc<Mutex<Option<u64>>>,
}

impl ClipboardSync {
    pub fn new(runtime: Handle) -> Self {
        Self { runtime, last: Arc::default() }
    }

    /// Offers the local clipboard to the guest if it changed since the last exchange.
    pub fn offer_local(&self, session: SessionHandle) {
        let last = self.last.clone();
        self.runtime.spawn_blocking(move || {
            let Some(mut clipboard) = open() else { return };
            let text = clipboard.get_text().ok().filter(|t| !t.is_empty());
            let image = clipboard.get_image().ok().map(|i| Rgba {
                width: i.width,
                height: i.height,
                pixels: i.bytes.into_owned(),
            });
            let print = fingerprint(text.as_deref(), image.as_ref());
            if text.is_none() && image.is_none() || *last.lock().expect("clipboard lock") == Some(print) {
                return;
            }
            let png = image.as_ref().and_then(encode_png);
            debug!(text = text.as_ref().map(String::len), png = png.as_ref().map(Vec::len), "offering clipboard");
            *last.lock().expect("clipboard lock") = Some(print);
            session.clipboard_offer(ClipboardContent { text, png });
        });
    }

    /// Puts content copied in the guest onto the local clipboard.
    pub fn set_local(&self, content: ClipboardContent) {
        let last = self.last.clone();
        self.runtime.spawn_blocking(move || {
            let Some(mut clipboard) = open() else { return };
            if let Some(text) = &content.text {
                if let Err(e) = clipboard.set_text(text.clone()) {
                    warn!("setting clipboard text: {e}");
                    return;
                }
                *last.lock().expect("clipboard lock") = Some(fingerprint(Some(text), None));
            } else if let Some(png) = &content.png {
                let Some(image) = decode_png(png) else {
                    warn!("guest clipboard image is not a valid PNG");
                    return;
                };
                let data = arboard::ImageData {
                    width: image.width,
                    height: image.height,
                    bytes: Cow::Borrowed(&image.pixels),
                };
                if let Err(e) = clipboard.set_image(data) {
                    warn!("setting clipboard image: {e}");
                    return;
                }
                *last.lock().expect("clipboard lock") = Some(fingerprint(None, Some(&image)));
            }
        });
    }
}

fn open() -> Option<arboard::Clipboard> {
    arboard::Clipboard::new().map_err(|e| warn!("clipboard unavailable: {e}")).ok()
}

fn fingerprint(text: Option<&str>, image: Option<&Rgba>) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    if let Some(i) = image {
        (i.width, i.height).hash(&mut h);
        i.pixels.hash(&mut h);
    }
    h.finish()
}

fn encode_png(image: &Rgba) -> Option<Vec<u8>> {
    let (w, h) = (u32::try_from(image.width).ok()?, u32::try_from(image.height).ok()?);
    if image.pixels.len() != image.width * image.height * 4 {
        return None;
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&image.pixels).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// Decodes any PNG (palette, grey, 16-bit, with or without alpha) to RGBA8.
fn decode_png(bytes: &[u8]) -> Option<Rgba> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let pixels = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        other => {
            debug!(?other, "unexpected PNG colour type after normalisation");
            return None;
        }
    };
    Some(Rgba { width: info.width as usize, height: info.height as usize, pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip() {
        let image = Rgba { width: 3, height: 2, pixels: (0..24).collect() };
        let png = encode_png(&image).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let back = decode_png(&png).unwrap();
        assert_eq!((back.width, back.height), (3, 2));
        assert_eq!(back.pixels, image.pixels);
        assert_eq!(fingerprint(None, Some(&back)), fingerprint(None, Some(&image)));
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_png(b"not a png").is_none());
        assert!(encode_png(&Rgba { width: 2, height: 2, pixels: vec![0; 3] }).is_none());
    }
}
