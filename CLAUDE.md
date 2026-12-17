# spice-client

Native SPICE remote desktop client in Rust, macOS first. README.md covers usage, features and layout.

## Crates

- `spice-proto`: wire format only (link handshake, channel messages, VDAgent), no I/O.
- `spice-codecs`: image decoders (QUIC, LZ, GLZ, LZ4, JPEG) to `Pixmap` (0xAARRGGBB, top-down), pure-Rust ports.
- `spice-usbredir`: usbredir protocol and host, macOS `IOUSBHost` backend (`src/macos.rs`).
- `spice-session`: tokio session, TLS, channel engine, software canvas, agent. UI-agnostic: `Session::connect`
  returns a `SessionHandle`; the UI receives `SessionEvent`s and reads the shared primary surface on `Invalidate`.
- `spice-viewer`: winit + softbuffer window, keymap, clipboard, bookmarks, keychain, macOS UI in `src/ui/macos/`.

## Rules

- Workspace has `unsafe_code = "deny"`. Only `spice-viewer/src/ui/macos/manager.rs` (objc2 controller class) and
  `spice-usbredir/src/macos.rs` (IOUSBHost) allow unsafe. Don't add new exceptions without asking.
- macOS UI is native AppKit through objc2 (NSAlert sheets, NSWindow, NSTableView, menus), not drawn into the softbuffer
  window. `ui/prompt.rs` (drawn password prompt) is only the non-macOS fallback.
- Don't advertise a capability the client can't handle; the server then won't use it.
- Commit only when asked, to `master`. Remote `origin` is github.com:mindnever/spice-client (SSH); push only when asked.

## Checks

```sh
cargo fmt --all            # rustfmt.toml: max_width 120
cargo clippy --workspace --all-targets
cargo test --workspace
```

There is no CI, so run these by hand before reporting work as done.

`scripts/bundle-macos.sh [--universal]` builds `target/bundle/SPICE Viewer.app`. Homebrew's `cargo` comes first in
PATH and has no cross targets, so `--universal` calls rustup's `cargo`/`rustc` by path.

- Codec tests compare against fixtures from the C reference encoders (`crates/spice-codecs/tests/fixtures/`) and find
  them through `env!("CARGO_MANIFEST_DIR")`. If they fail with "no ... fixtures found" after the repo has moved,
  run `cargo clean -p spice-codecs`.
- Ignored tests need hardware or a server: `USB_TEST=VID:PID cargo test -p spice-usbredir --test live -- --ignored`
  (resets the device).
- `crates/spice-session/examples/snapshot.rs` drives a headless session against a live server and writes a PPM. Env:
  `SPICE_PASSWORD`, `SPICE_INSECURE`, `SPICE_CA_FILE`, `SPICE_RESIZE`, `SPICE_CLIPBOARD(_PNG)`, `SPICE_TYPE`,
  `SPICE_MOTION`, `SPICE_USB`, `SPICE_COMPOSITE`.

## Testing against a server

- QEMU accepts one SPICE client per VM; a second connection kicks the first.
- Use local Docker QEMU VMs on host ports 160xx (5900 is taken). Don't connect to the developer's own VMs unless asked.
- The terminal has no accessibility permission, so GUI clicks can't be automated; the developer does click-testing.

## Known gotchas

- objc2 0.6 `define_class!`: methods returning `Retained<_>` need `#[unsafe(method_id(...))]`, and `?` doesn't work
  inside them; move the logic into a plain helper returning `Option`.
- winit 0.30 on macOS: `u64::from(window.id())` is the NSWindow pointer. Menus can be added in `resumed`; menu key
  equivalents (⌘O…) are handled before winit's keyDown.
- SPICE MJPEG frames have no Huffman tables; an AVI1 APP0 marker is inserted after SOI so zune-jpeg uses the defaults.
