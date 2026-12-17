//! Saved connections ("bookmarks") and parsing of typed addresses.
//!
//! Bookmarks live in a small TOML file in the user's configuration
//! directory. Passwords are never written there: they stay in the platform
//! credential store under the same `host:port` account the password dialog
//! uses (see [`crate::keychain`]).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use spice_session::Config;
use spice_session::usb_devices::DeviceSelector;
use tracing::warn;

/// A connection the viewer can open: server settings plus viewer options.
#[derive(Debug, Clone)]
pub struct Connection {
    pub config: Config,
    /// Resize the guest display to follow the window.
    pub resize_guest: bool,
    /// Map guest pixels to physical instead of logical window pixels.
    pub hidpi: bool,
    /// USB devices to forward (from the command line only).
    pub usb: Vec<DeviceSelector>,
}

/// A saved connection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Bookmark {
    pub id: u64,
    pub name: String,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_port: Option<u16>,
    /// CA certificate (PEM) used to verify the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_subject: Option<String>,
    /// Skip server certificate verification.
    pub insecure: bool,
    pub resize_guest: bool,
    /// Use the full resolution of HiDPI screens.
    pub hidpi: bool,
    /// Experimental: offer composite drawing to the server.
    pub experimental_composite: bool,
}

impl Bookmark {
    /// A new, unsaved bookmark with the usual defaults.
    pub fn new() -> Self {
        Self { resize_guest: true, ..Default::default() }
    }

    /// A bookmark pre-filled from a typed address.
    pub fn from_config(config: &Config) -> Self {
        Self {
            name: config.title.clone().unwrap_or_else(|| config.host.clone()),
            host: config.host.clone(),
            port: config.port,
            tls_port: config.tls_port,
            host_subject: config.tls.host_subject.clone(),
            insecure: config.tls.insecure,
            ..Self::new()
        }
    }

    /// `host:port`, with the TLS port when there is one.
    pub fn address(&self) -> String {
        let mut s = self.host.clone();
        if let Some(port) = self.port {
            let _ = write!(s, ":{port}");
        }
        if let Some(tls) = self.tls_port {
            let _ = if self.port.is_some() { write!(s, " (TLS {tls})") } else { write!(s, ":{tls} (TLS)") };
        }
        s
    }

    /// Checks the fields a connection needs.
    pub fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty() {
            bail!("The host name is empty.");
        }
        if self.host.contains(char::is_whitespace) {
            bail!("The host name must not contain spaces.");
        }
        Ok(())
    }

    pub fn connection(&self) -> Result<Connection> {
        self.validate()?;
        let mut config = Config {
            host: self.host.trim().to_owned(),
            port: self.port,
            tls_port: self.tls_port,
            title: Some(self.display_name().to_owned()),
            ..Default::default()
        };
        config.tls.host_subject = self.host_subject.clone();
        config.tls.insecure = self.insecure;
        config.composite = self.experimental_composite;
        if let Some(path) = &self.ca_file {
            config.tls.ca_pem = Some(read_ca(path)?);
        }
        default_port(&mut config);
        Ok(Connection { config, resize_guest: self.resize_guest, hidpi: self.hidpi, usb: Vec::new() })
    }

    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() { &self.host } else { &self.name }
    }
}

/// Reads a CA certificate file.
pub fn read_ca(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

/// Uses the standard SPICE port when neither port is given.
pub fn default_port(config: &mut Config) {
    if config.port.is_none() && config.tls_port.is_none() {
        config.port = Some(5900);
    }
}

/// Parses an address typed by the user: `spice://…`, `spice+tls://…`,
/// `host`, `host:port`, `[v6]:port` or the path of a `.vv` file.
pub fn parse_address(input: &str) -> Result<Config> {
    let input = input.trim();
    if input.is_empty() {
        bail!("Enter a host name or spice:// address.");
    }
    let mut config = if input.contains("://") {
        Config::from_uri(input)?
    } else if input.ends_with(".vv") || input.starts_with('/') || input.starts_with('~') {
        let path = match input.strip_prefix("~/") {
            Some(rest) => home().context("no home directory")?.join(rest),
            None => PathBuf::from(input),
        };
        Config::from_vv_file(&path)?
    } else {
        Config::from_uri(&format!("spice://{input}")).with_context(|| format!("{input:?} is not a valid address"))?
    };
    default_port(&mut config);
    Ok(config)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "bookmark")]
    bookmarks: Vec<Bookmark>,
}

/// The bookmarks file in the user's configuration directory.
pub fn default_path() -> Option<PathBuf> {
    let dir = if cfg!(target_os = "macos") {
        home()?.join("Library/Application Support")
    } else if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(xdg)
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else {
        home()?.join(".config")
    };
    Some(dir.join("spice-viewer").join("bookmarks.toml"))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Loads bookmarks; a missing file is an empty list, a broken one is logged.
pub fn load(path: &Path) -> Vec<Bookmark> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            warn!("reading {}: {e}", path.display());
            return Vec::new();
        }
    };
    match toml::from_str::<File>(&text) {
        Ok(file) => file.bookmarks,
        Err(e) => {
            warn!("ignoring unreadable bookmarks file {}: {e}", path.display());
            Vec::new()
        }
    }
}

/// Saves bookmarks atomically (write a temporary file, then rename).
pub fn save(path: &Path, bookmarks: &[Bookmark]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = toml::to_string_pretty(&File { bookmarks: bookmarks.to_vec() }).context("encoding bookmarks")?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// An id not used by any of `bookmarks`.
pub fn next_id(bookmarks: &[Bookmark]) -> u64 {
    bookmarks.iter().map(|b| b.id).max().map_or(1, |m| m + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spice-viewer-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("bookmarks.toml")
    }

    #[test]
    fn round_trip() {
        let path = temp_path("round-trip");
        let list = vec![
            Bookmark { id: 1, name: "Work".into(), host: "10.0.0.1".into(), port: Some(5906), ..Bookmark::new() },
            Bookmark {
                id: 2,
                name: "Secure".into(),
                host: "vm.example".into(),
                tls_port: Some(5901),
                ca_file: Some("/tmp/ca.pem".into()),
                host_subject: Some("CN=vm".into()),
                insecure: false,
                resize_guest: false,
                hidpi: true,
                experimental_composite: true,
                ..Default::default()
            },
        ];
        save(&path, &list).unwrap();
        assert_eq!(load(&path), list);
        assert_eq!(next_id(&list), 3);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn missing_or_broken_file_is_empty() {
        let path = temp_path("broken");
        assert!(load(&path).is_empty());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "this is [not toml").unwrap();
        assert!(load(&path).is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn hidpi_is_off_in_old_files() {
        let file: File = toml::from_str("[[bookmark]]\nid = 1\nhost = \"h\"\nresize_guest = true\n").unwrap();
        assert!(!file.bookmarks[0].hidpi);
        assert!(!file.bookmarks[0].connection().unwrap().hidpi);
        assert!(Bookmark { hidpi: true, ..file.bookmarks[0].clone() }.connection().unwrap().hidpi);
    }

    #[test]
    fn composite_is_off_by_default() {
        let file: File = toml::from_str("[[bookmark]]\nid = 1\nhost = \"h\"\n").unwrap();
        assert!(!file.bookmarks[0].connection().unwrap().config.composite);
        assert!(!Bookmark::new().experimental_composite);
        let on = Bookmark { experimental_composite: true, ..file.bookmarks[0].clone() };
        assert!(on.connection().unwrap().config.composite);
    }

    #[test]
    fn addresses() {
        let c = parse_address("host").unwrap();
        assert_eq!((c.host.as_str(), c.port, c.tls_port), ("host", Some(5900), None));
        let c = parse_address(" 10.0.4.1:5906 ").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("10.0.4.1", Some(5906)));
        let c = parse_address("[::1]:5901").unwrap();
        assert_eq!((c.host.as_str(), c.port), ("::1", Some(5901)));
        let c = parse_address("spice+tls://h:5901").unwrap();
        assert_eq!((c.port, c.tls_port), (None, Some(5901)));
        assert!(parse_address("").is_err());
        assert!(parse_address("a b").is_err());
        assert!(parse_address("host:notaport").is_err());
    }

    #[test]
    fn bookmark_to_connection() {
        let b = Bookmark { host: "h".into(), ..Bookmark::new() };
        let c = b.connection().unwrap();
        assert_eq!(c.config.port, Some(5900));
        assert_eq!(c.config.title.as_deref(), Some("h"));
        assert!(c.resize_guest);
        assert!(Bookmark::new().connection().is_err());
        assert_eq!(
            Bookmark { host: "h".into(), port: Some(1), tls_port: Some(2), ..b.clone() }.address(),
            "h:1 (TLS 2)"
        );
        assert_eq!(Bookmark { host: "h".into(), tls_port: Some(2), ..b }.address(), "h:2 (TLS)");
    }
}
