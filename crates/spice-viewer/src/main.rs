//! `spice-viewer`: a native SPICE remote desktop client.

mod app;
mod bookmarks;
mod clipboard;
mod keychain;
mod keymap;
mod locks;
mod render;
mod ui;
mod usb;
mod viewer;

use anyhow::{Context, Result, bail};
use bookmarks::Connection;
use clap::Parser;
use spice_session::Config;
use spice_session::usb_devices::{self, DeviceSelector};
use std::io::BufRead;
use std::path::PathBuf;
use winit::event_loop::EventLoop;

#[derive(Debug, Parser)]
#[command(version, about = "Native SPICE remote desktop client")]
struct Cli {
    /// `spice://host:port[?tls-port=N]`, `spice+tls://host:port` or a `.vv` connection file.
    /// Without one, the connection manager opens (macOS).
    target: Option<String>,
    /// Server host (alternative to TARGET).
    #[arg(long, conflicts_with = "target")]
    host: Option<String>,
    /// Plain-text port.
    #[arg(long, short)]
    port: Option<u16>,
    /// TLS port.
    #[arg(long)]
    tls_port: Option<u16>,
    /// Read the password from the first line of standard input. Without a
    /// password the viewer uses a saved one, or asks if the server needs one.
    #[arg(long)]
    password_stdin: bool,
    /// CA certificate (PEM) used to verify the server.
    #[arg(long)]
    ca_file: Option<PathBuf>,
    /// Expected certificate subject, e.g. "C=IL, O=Red Hat, CN=host".
    #[arg(long)]
    host_subject: Option<String>,
    /// Do not verify the server certificate (insecure; testing only).
    #[arg(long)]
    insecure: bool,
    /// Do not resize the guest display to match the window.
    #[arg(long)]
    no_resize_guest: bool,
    /// Use the full resolution of HiDPI screens: one guest pixel per physical
    /// pixel. Set display scaling in the guest to keep text readable.
    #[arg(long)]
    hidpi: bool,
    /// Experimental: let the guest send composite (XRender) drawing commands
    /// instead of finished images. Only old X11 QXL drivers make use of it.
    #[arg(long)]
    experimental_composite: bool,
    /// Forward this USB device to the guest (can be repeated; hexadecimal ids
    /// as printed by --list-usb).
    #[arg(long, value_name = "VID:PID[:SERIAL]")]
    usb: Vec<DeviceSelector>,
    /// Print the connected USB devices and exit.
    #[arg(long)]
    list_usb: bool,
}

/// The connection named on the command line, if any.
fn build_connection(cli: &Cli) -> Result<Option<Connection>> {
    if !cli.usb.is_empty() && !usb_devices::SUPPORTED {
        bail!("USB redirection is not supported on this platform");
    }
    let mut config = match (&cli.target, &cli.host) {
        (Some(t), _) if t.contains("://") => Config::from_uri(t)?,
        (Some(t), _) => Config::from_vv_file(t.as_ref())?,
        (None, Some(host)) => Config { host: host.clone(), ..Default::default() },
        (None, None) if !cli.usb.is_empty() => bail!("--usb needs a server to connect to"),
        (None, None) if cfg!(target_os = "macos") => return Ok(None),
        (None, None) => bail!("give a spice:// URI, a .vv file or --host"),
    };
    if cli.port.is_some() {
        config.port = cli.port;
    }
    if cli.tls_port.is_some() {
        config.tls_port = cli.tls_port;
    }
    bookmarks::default_port(&mut config);
    if let Some(path) = &cli.ca_file {
        config.tls.ca_pem = Some(bookmarks::read_ca(path)?);
    }
    if cli.host_subject.is_some() {
        config.tls.host_subject = cli.host_subject.clone();
    }
    config.tls.insecure |= cli.insecure;
    config.composite = cli.experimental_composite;
    if cli.password_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).context("reading password")?;
        config.password = Some(line.trim_end_matches(['\r', '\n']).to_owned());
    } else if let Ok(pw) = std::env::var("SPICE_PASSWORD") {
        config.password = Some(pw);
    }
    Ok(Some(Connection { config, resize_guest: !cli.no_resize_guest, hidpi: cli.hidpi, usb: cli.usb.clone() }))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,winit=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    if cli.list_usb {
        print!("{}", usb::describe_devices(&usb_devices::list_devices()));
        return Ok(());
    }
    let initial = build_connection(&cli)?;

    let runtime = tokio::runtime::Runtime::new().context("starting runtime")?;
    let event_loop = EventLoop::<app::AppEvent>::with_user_event().build().context("creating event loop")?;
    let shared = viewer::Shared {
        runtime: runtime.handle().clone(),
        proxy: event_loop.create_proxy(),
        clipboard_sync: clipboard::ClipboardSync::new(runtime.handle().clone()),
    };
    let mut app = app::App::new(shared, initial);
    event_loop.run_app(&mut app).context("event loop")?;
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    match app.exit_error() {
        Some(e) => bail!("{e}"),
        None => Ok(()),
    }
}
