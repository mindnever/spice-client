//! Headless smoke test: connects, logs session events and writes the primary
//! surface to a PPM file.
//!
//! ```text
//! SPICE_PASSWORD=secret cargo run -p spice-session --example snapshot -- spice://host:5900 out.ppm [seconds]
//! ```

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use spice_session::{Config, Session, SessionEvent, SharedSurface};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into())).init();
    let args: Vec<String> = std::env::args().collect();
    let [_, uri, out, rest @ ..] = args.as_slice() else {
        return Err("usage: snapshot <spice-uri> <out.ppm> [seconds]".into());
    };
    let seconds: u64 = rest.first().map_or(Ok(5), |s| s.parse())?;
    let mut config = Config::from_uri(uri)?;
    config.password = std::env::var("SPICE_PASSWORD").ok().or(config.password);
    config.tls.insecure = std::env::var_os("SPICE_INSECURE").is_some();
    config.tls.host_subject = std::env::var("SPICE_HOST_SUBJECT").ok();
    config.composite = std::env::var_os("SPICE_COMPOSITE").is_some();
    if let Ok(ca) = std::env::var("SPICE_CA_FILE") {
        config.tls.ca_pem = Some(std::fs::read_to_string(ca)?);
    }

    let primary: Arc<Mutex<Option<SharedSurface>>> = Arc::default();
    let area: Arc<Mutex<Option<spice_session::Rect>>> = Arc::default();
    let invalidations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink = {
        let primary = primary.clone();
        let area = area.clone();
        let invalidations = invalidations.clone();
        Arc::new(move |event: SessionEvent| match event {
            SessionEvent::PrimarySurface { surface, .. } => {
                let (w, h) = {
                    let p = surface.lock().unwrap();
                    (p.width, p.height)
                };
                println!("event: primary surface {w}x{h}");
                *primary.lock().unwrap() = Some(surface);
                *area.lock().unwrap() = None;
            }
            SessionEvent::DisplayArea { rect, .. } => {
                println!("event: display area {}x{} at {},{}", rect.width(), rect.height(), rect.left, rect.top);
                *area.lock().unwrap() = Some(rect);
            }
            SessionEvent::Invalidate { .. } => {
                invalidations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            SessionEvent::Cursor(Some(c)) => println!("event: cursor {}x{}", c.width, c.height),
            SessionEvent::Clipboard(c) => {
                println!("event: clipboard text={:?} png={:?} bytes", c.text, c.png.as_ref().map(Vec::len));
            }
            other => println!("event: {other:?}"),
        })
    };
    let handle = Session::connect(config, sink).await?;
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    // Forward a USB device: SPICE_USB=VID:PID[:SERIAL].
    let mut usb = None;
    if let Ok(selector) = std::env::var("SPICE_USB") {
        let selector: spice_session::usb_devices::DeviceSelector = selector.parse()?;
        let devices = spice_session::usb_devices::list_devices();
        let device = selector.select(&devices)?;
        println!("request: forward {}", device.name());
        handle.usb_attach(device.id);
        usb = Some(device.id);
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
    // Ask the guest agent for each resolution in SPICE_RESIZE ("1280x800,1024x768").
    for size in std::env::var("SPICE_RESIZE").unwrap_or_default().split(',').filter(|s| !s.is_empty()) {
        let (w, h) = size.split_once('x').ok_or("SPICE_RESIZE: expected WxH")?;
        println!("request: resize to {size}");
        handle.resize(w.parse()?, h.parse()?);
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
    // Offer text (SPICE_CLIPBOARD) and/or a PNG file (SPICE_CLIPBOARD_PNG) to the guest.
    let offer = spice_session::ClipboardContent {
        text: std::env::var("SPICE_CLIPBOARD").ok(),
        png: std::env::var_os("SPICE_CLIPBOARD_PNG").map(std::fs::read).transpose()?,
    };
    if !offer.is_empty() {
        println!("request: offer clipboard text={:?} png={:?} bytes", offer.text, offer.png.as_ref().map(Vec::len));
        handle.clipboard_offer(offer);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Type SPICE_TYPE: text, "\n" for Enter, "{ctrl+shift+v}"-style chords.
    if let Ok(script) = std::env::var("SPICE_TYPE") {
        type_script(&handle, &script.replace("\\n", "\n")).await;
        tokio::time::sleep(Duration::from_secs(seconds.min(20))).await;
    }
    // Relative motion (server mouse mode): SPICE_MOTION=<count>.
    if let Ok(count) = std::env::var("SPICE_MOTION") {
        for _ in 0..count.parse::<u32>()? {
            handle.mouse_motion(3, 2, 0);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    handle.mouse_position(0, 10, 10, 0);
    tokio::time::sleep(Duration::from_millis(500)).await;

    println!("invalidations: {}", invalidations.load(std::sync::atomic::Ordering::Relaxed));
    let surface = primary.lock().unwrap().clone().ok_or("no primary surface received")?;
    let pixmap = surface.lock().unwrap().clone();
    // Save only the visible display area (the whole surface if none was reported).
    let full = spice_session::Rect::new(0, 0, pixmap.width as i32, pixmap.height as i32);
    let rect = area.lock().unwrap().unwrap_or(full).intersect(&full);
    let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
    write!(file, "P6\n{} {}\n255\n", rect.width(), rect.height())?;
    for y in rect.top..rect.bottom {
        for p in &pixmap.row(y as u32)[rect.left as usize..rect.right as usize] {
            file.write_all(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8])?;
        }
    }
    println!("wrote {}x{} (surface {}x{}) to {out}", rect.width(), rect.height(), pixmap.width, pixmap.height);
    if let Some(device) = usb {
        handle.usb_detach(device);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    handle.disconnect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// Types a script: plain text (US layout), with `{a+b+c}` chords such as
/// `{ctrl+shift+v}` or `{enter}`, and `{wait}` for a 2-second pause.
async fn type_script(handle: &spice_session::SessionHandle, script: &str) {
    let mut rest = script;
    while !rest.is_empty() {
        if let Some(chord) = rest.strip_prefix('{').and_then(|r| r.split_once('}')) {
            let (chord, after) = chord;
            if chord == "wait" {
                tokio::time::sleep(Duration::from_secs(2)).await;
                rest = after;
                continue;
            }
            let codes: Vec<u16> = chord.split('+').filter_map(named_key).collect();
            for &c in &codes {
                handle.key(c, true);
            }
            for &c in codes.iter().rev() {
                handle.key(c, false);
            }
            rest = after;
        } else {
            let c = rest.chars().next().unwrap();
            rest = &rest[c.len_utf8()..];
            let Some((code, shift)) = scancode(c) else { continue };
            if shift {
                handle.key(0x2a, true);
            }
            handle.key(code, true);
            handle.key(code, false);
            if shift {
                handle.key(0x2a, false);
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn named_key(name: &str) -> Option<u16> {
    Some(match name {
        "ctrl" => 0x1d,
        "shift" => 0x2a,
        "alt" => 0x38,
        "super" => 0x15b,
        "enter" => 0x1c,
        "esc" => 0x01,
        "tab" => 0x0f,
        "backspace" => 0x0e,
        key => return scancode(key.chars().next()?).map(|(code, _)| code),
    })
}

/// US-layout scancode (and whether Shift is needed) for printable ASCII.
fn scancode(c: char) -> Option<(u16, bool)> {
    const ROWS: [(&str, &str, u16); 4] = [
        ("1234567890-=", "!@#$%^&*()_+", 0x02),
        ("qwertyuiop[]", "QWERTYUIOP{}", 0x10),
        ("asdfghjkl;'`", "ASDFGHJKL:\"~", 0x1e),
        ("zxcvbnm,./", "ZXCVBNM<>?", 0x2c),
    ];
    match c {
        ' ' => return Some((0x39, false)),
        '\n' => return Some((0x1c, false)),
        '\\' => return Some((0x2b, false)),
        '|' => return Some((0x2b, true)),
        _ => {}
    }
    ROWS.iter().find_map(|(plain, shifted, base)| {
        // '`' sits at 0x29, right after the home row's quote (0x28).
        let pos = |row: &str| row.chars().position(|r| r == c);
        pos(plain).map(|i| (base + i as u16, false)).or_else(|| pos(shifted).map(|i| (base + i as u16, true)))
    })
}
