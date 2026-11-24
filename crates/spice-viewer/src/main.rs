//! `spice-viewer`: a native SPICE remote desktop client.

mod app;
mod keymap;
mod render;

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use clap::Parser;
use spice_session::{Config, Session, SessionEvent};
use winit::event_loop::EventLoop;

#[derive(Debug, Parser)]
#[command(version, about = "Native SPICE remote desktop client")]
struct Cli {
    /// `spice://host:port[?tls-port=N]`, `spice+tls://host:port` or a `.vv` connection file.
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
    /// Read the password from the first line of standard input.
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
}

fn build_config(cli: &Cli) -> Result<Config> {
    let mut config = match (&cli.target, &cli.host) {
        (Some(t), _) if t.contains("://") => Config::from_uri(t)?,
        (Some(t), _) => Config::from_vv_file(t.as_ref())?,
        (None, Some(host)) => Config { host: host.clone(), ..Default::default() },
        (None, None) => bail!("give a spice:// URI, a .vv file or --host"),
    };
    if cli.port.is_some() {
        config.port = cli.port;
    }
    if cli.tls_port.is_some() {
        config.tls_port = cli.tls_port;
    }
    if config.port.is_none() && config.tls_port.is_none() {
        config.port = Some(5900);
    }
    if let Some(path) = &cli.ca_file {
        let pem = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        config.tls.ca_pem = Some(pem);
    }
    if cli.host_subject.is_some() {
        config.tls.host_subject = cli.host_subject.clone();
    }
    config.tls.insecure |= cli.insecure;
    if cli.password_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).context("reading password")?;
        config.password = Some(line.trim_end_matches(['\r', '\n']).to_owned());
    } else if let Ok(pw) = std::env::var("SPICE_PASSWORD") {
        config.password = Some(pw);
    }
    Ok(config)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,winit=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let config = build_config(&cli)?;
    let title = config.title.clone().unwrap_or_else(|| format!("{} - SPICE", config.host));

    let runtime = tokio::runtime::Runtime::new().context("starting runtime")?;
    let event_loop = EventLoop::<SessionEvent>::with_user_event().build().context("creating event loop")?;
    let proxy = Mutex::new(event_loop.create_proxy());
    let sink = Arc::new(move |event| {
        let _ = proxy.lock().expect("proxy lock").send_event(event);
    });

    let handle = runtime.block_on(Session::connect(config, sink)).context("connecting")?;
    let mut app = app::App::new(handle, title, !cli.no_resize_guest);
    event_loop.run_app(&mut app).context("event loop")?;
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    match app.exit_error() {
        Some(e) => bail!("disconnected: {e}"),
        None => Ok(()),
    }
}
