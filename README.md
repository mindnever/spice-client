# spice-client

A native [SPICE](https://www.spice-space.org/) remote desktop client written in Rust:
safe Rust throughout (`unsafe_code = "deny"`), and the image codecs are pure-Rust ports. The only exceptions are
the Objective-C class behind the macOS connection manager (`crates/spice-viewer/src/ui/macos/manager.rs`) and the
`IOUSBHost` backend for USB redirection (`crates/spice-usbredir/src/macos.rs`).

```sh
cargo run --release -p spice-viewer -- spice://host:5900
cargo run --release -p spice-viewer -- spice+tls://host:5901 --ca-file ca-cert.pem
cargo run --release -p spice-viewer -- connection.vv            # virt-manager / oVirt file
echo secret | cargo run --release -p spice-viewer -- spice://host:5900 --password-stdin
```

The password can also come from `SPICE_PASSWORD`. When none is given, the viewer tries a password saved in the
system keychain, then no password. If the server refuses, a password dialog opens. Tick "Remember password"
to save it in the macOS Keychain, Windows Credential Manager or Secret Service under `spice-viewer` / `host:port`. For TLS, `--host-subject "C=..,O=..,CN=.."` checks the
certificate subject instead of the host name, and `--insecure` turns verification off.

**Connection manager (macOS):** run `spice-viewer` without a target, or use **Connection → Connections…** (⌘O) /
**Connect to Address…** (⌘K). It lists bookmarks (stored in `~/Library/Application Support/spice-viewer/bookmarks.toml`;
passwords stay in the Keychain) and takes ad-hoc addresses (`host:port`, `spice://…` or a `.vv` path). **Open** /
**Connect** replaces the session in the current viewer window; **Open in New Window** / **Connect in New Window** adds
a window. Each window has its own session. The app quits when no viewer window and no manager window are left.

**Keys:** Ctrl+Alt releases the pointer grab (server mouse mode), Ctrl+Alt+F toggles full screen and Ctrl+Alt+H toggles
HiDPI mode for the current session.

**HiDPI / 4K screens:** by default one guest pixel covers one *logical* pixel, so on a 2x screen the guest runs at half
the screen's resolution and is enlarged. `--hidpi` (or "Use full display resolution" in a bookmark) uses one guest pixel
per *physical* pixel, which is sharp but needs some setup in the guest:

- Set display scaling in the guest (200% for a 2x screen), otherwise text and icons are tiny.
- Give the guest enough video memory. A 3840x2160 frame takes about 32 MB, so a QXL device with less `vgamem` may refuse
  the mode; the picture is then scaled to the window as before.

## USB redirection (macOS)

Pick devices in the **USB** menu; they go to the guest of the current viewer window until you untick them, unplug them or
close the window. On the command line:

```sh
spice-viewer --list-usb                                  # VID:PID[:SERIAL] of the connected devices
spice-viewer spice://host:5900 --usb 1366:0101           # repeat --usb for more devices
```

The virtual machine needs a USB controller and one redirection channel per device. For QEMU:

```
-device qemu-xhci
-chardev spicevmc,name=usbredir,id=usb1 -device usb-redir,chardev=usb1
```

or `<redirdev bus='usb' type='spicevmc'/>` in libvirt.

**Which devices work:** a device that no macOS driver and no other program uses (debug probes, measurement devices,
programmers…) needs no special rights. macOS only lets a program take a device away from its driver (disks, keyboards,
webcams, audio) if it runs as root or has the `com.apple.vm.device-access` entitlement, which Apple grants to signed apps.
Without either, such devices are reported as in use. Running the viewer with `sudo` is good for a test, but it may not
find your bookmarks and saved passwords.

Every transfer crosses the network, so latency limits the throughput of devices that wait for each answer. Isochronous
devices (audio, webcams) need a fast, steady connection. USB 3 bulk streams are not supported.

## Features

| Area | Supported |
|---|---|
| Transport | TCP, TLS (rustls) with CA / host-name / host-subject verification, ticket auth (RSA-OAEP) |
| Launch | `spice://` and `spice+tls://` URIs, `.vv` connection files, bookmarks and ad-hoc addresses (macOS manager), several windows |
| Channels | main, display, inputs, cursor, usbredir |
| Images | QUIC, LZ, GLZ (shared dictionary), zlib-GLZ, LZ4, JPEG, JPEG+alpha, raw bitmaps, image and palette caches |
| Drawing | fill (solid and pattern), copy, blend, opaque, transparent, alpha blend, copy-bits, blackness/whiteness/invert, 1-bit masks, clipping, 16/32-bit surfaces |
| Video | MJPEG streams |
| Input | PC/XT scancodes, client mouse mode (absolute) and server mouse mode (pointer grab, relative), wheel, motion flow control |
| USB redirection | macOS only: control, bulk, interrupt and isochronous transfers, several devices |
| Guest agent | resizes the guest to fit the window, two-way text clipboard (with CRLF conversion) |

**Not supported:** audio, USB redirection on Linux and Windows, smartcard and webdav channels, SASL, H.264/VP8 streams, rop3/stroke/text/composite drawing commands, migration.
The client does not advertise these capabilities, so a server will not use them.

## Layout

```
crates/
  spice-proto/    wire format: link handshake, per-channel messages, VDAgent protocol (no I/O)
  spice-codecs/   image decoders -> Pixmap (0xAARRGGBB, top-down)
  spice-usbredir/ USB redirection host: usbredir protocol, transfer handling, macOS IOUSBHost backend
  spice-session/  tokio session: transport/TLS, channel engine, software canvas, agent
  spice-viewer/   winit + softbuffer window, keymap, clipboard (arboard)
```

`spice-session` is UI-agnostic. `Session::connect(config, event_sink)` returns a `SessionHandle` for input.
The UI receives `SessionEvent`s and reads the primary surface (`Arc<Mutex<Pixmap>>`) whenever it gets `Invalidate`.

## Testing

```sh
cargo test --workspace
```

- **Codecs:** the QUIC, LZ and GLZ decoders are checked bit-exactly against fixtures produced by the C reference encoders (spice-common and spice-server). They are also fed truncated and corrupted input.
- **Protocol:** `crates/spice-session/tests/mock_server.rs` runs a real RSA link handshake, ack/ping handling and main-channel initialisation against an in-process server.
- **Live server:** the `snapshot` example connects to a real server and writes the screen to a PPM file:

  ```sh
  SPICE_PASSWORD=pw cargo run -p spice-session --example snapshot -- spice://host:5900 out.ppm 10
  ```
- **USB redirection:** the host is tested with a scripted device, and `crates/spice-session/tests/usb.rs` forwards a fake
  device to a mock server. To test with a real device that no driver uses (it is reset):

  ```sh
  USB_TEST=1366:0101 cargo test -p spice-usbredir --test live -- --ignored --nocapture
  SPICE_USB=1366:0101 cargo run -p spice-session --example snapshot -- spice://host:5900 out.ppm 10
  ```
