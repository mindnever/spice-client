//! Connection configuration, built directly or parsed from a `spice://` URI or
//! a virt-viewer `.vv` connection file.

use std::path::Path;

use crate::{Error, Result};

/// TLS settings used for the secure port.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsOptions {
    /// PEM-encoded CA certificate(s) that must have signed the server certificate.
    pub ca_pem: Option<String>,
    /// Expected certificate subject (e.g. `C=IL, O=Red Hat, CN=host`). When set,
    /// it is checked instead of the host name.
    pub host_subject: Option<String>,
    /// Skip all certificate verification (testing only).
    pub insecure: bool,
}

/// Everything needed to connect to a SPICE server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub host: String,
    /// Plain-text port.
    pub port: Option<u16>,
    /// TLS port.
    pub tls_port: Option<u16>,
    pub password: Option<String>,
    pub tls: TlsOptions,
    /// Window title suggested by a `.vv` file.
    pub title: Option<String>,
    /// Experimental: offer the server composite drawing and A8 surfaces.
    pub composite: bool,
}

impl Config {
    /// Parses `spice://host[:port][?tls-port=N&password=P]` or
    /// `spice+tls://host:port` (port is then the TLS port).
    pub fn from_uri(uri: &str) -> Result<Self> {
        let url = url::Url::parse(uri).map_err(|e| Error::Config(format!("invalid URI {uri:?}: {e}")))?;
        let tls_scheme = match url.scheme() {
            "spice" => false,
            "spice+tls" => true,
            other => return Err(Error::Config(format!("unsupported URI scheme {other:?}"))),
        };
        let host = url.host_str().ok_or_else(|| Error::Config("URI has no host".into()))?;
        let host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
        let mut cfg = Config { host, ..Default::default() };
        if tls_scheme {
            cfg.tls_port = url.port();
        } else {
            cfg.port = url.port();
        }
        for (key, value) in url.query_pairs() {
            match &*key {
                "port" => cfg.port = Some(parse_port(&value)?),
                "tls-port" => cfg.tls_port = Some(parse_port(&value)?),
                "password" => cfg.password = Some(value.into_owned()),
                other => tracing::debug!("ignoring URI parameter {other:?}"),
            }
        }
        if cfg.port.is_none() && cfg.tls_port.is_none() {
            cfg.port = Some(5900);
        }
        Ok(cfg)
    }

    /// Reads a virt-viewer connection file.
    pub fn from_vv_file(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::from_vv_str(&text)
    }

    /// Parses the `[virt-viewer]` section of a `.vv` file.
    pub fn from_vv_str(text: &str) -> Result<Self> {
        let ini = ini::Ini::load_from_str(text).map_err(|e| Error::Config(format!("invalid .vv file: {e}")))?;
        let section =
            ini.section(Some("virt-viewer")).ok_or_else(|| Error::Config("missing [virt-viewer] section".into()))?;
        let get = |k: &str| section.get(k).map(str::trim).filter(|v| !v.is_empty());

        if let Some(kind) = get("type")
            && kind != "spice"
        {
            return Err(Error::Config(format!("unsupported connection type {kind:?}")));
        }
        let host = get("host").ok_or_else(|| Error::Config("missing host".into()))?.to_owned();
        // oVirt writes `port=-1` to mean "no plain-text port".
        let optional_port = |k: &str| match get(k) {
            Some("-1" | "0") | None => Ok(None),
            Some(v) => parse_port(v).map(Some),
        };
        let port = optional_port("port")?;
        let tls_port = optional_port("tls-port")?;
        if port.is_none() && tls_port.is_none() {
            return Err(Error::Config("neither port nor tls-port given".into()));
        }
        Ok(Config {
            composite: false,
            host,
            port,
            tls_port,
            password: get("password").map(str::to_owned),
            tls: TlsOptions {
                // .vv files store the PEM on one line with literal "\n" separators.
                ca_pem: get("ca").map(|ca| ca.replace("\\n", "\n")),
                host_subject: get("host-subject").map(str::to_owned),
                insecure: false,
            },
            title: get("title").map(str::to_owned),
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.host.is_empty() {
            return Err(Error::Config("host is empty".into()));
        }
        if self.port.is_none() && self.tls_port.is_none() {
            return Err(Error::Config("no port configured".into()));
        }
        if let Some(pw) = &self.password
            && pw.len() > spice_proto::consts::MAX_PASSWORD_LENGTH
        {
            return Err(Error::Config("password longer than 60 bytes".into()));
        }
        Ok(())
    }
}

fn parse_port(s: &str) -> Result<u16> {
    s.trim().parse().map_err(|_| Error::Config(format!("invalid port {s:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_forms() {
        let c = Config::from_uri("spice://example.org:5901?tls-port=5902&password=s3cret").unwrap();
        assert_eq!(
            (c.host.as_str(), c.port, c.tls_port, c.password.as_deref()),
            ("example.org", Some(5901), Some(5902), Some("s3cret"))
        );
        let c = Config::from_uri("spice+tls://[::1]:6000").unwrap();
        assert_eq!((c.host.as_str(), c.port, c.tls_port), ("::1", None, Some(6000)));
        assert_eq!(Config::from_uri("spice://h").unwrap().port, Some(5900));
        assert!(Config::from_uri("vnc://h:1").is_err());
    }

    #[test]
    fn vv_file() {
        let vv = "[virt-viewer]\ntype=spice\nhost=10.0.0.5\nport=-1\ntls-port=5901\npassword=pw\n\
                  ca=-----BEGIN CERTIFICATE-----\\nABC\\n-----END CERTIFICATE-----\\n\n\
                  host-subject=C=IL, O=Red Hat, CN=node1\ntitle=vm1\ndelete-this-file=1\n";
        let c = Config::from_vv_str(vv).unwrap();
        assert_eq!((c.host.as_str(), c.port, c.tls_port), ("10.0.0.5", None, Some(5901)));
        assert_eq!(c.tls.host_subject.as_deref(), Some("C=IL, O=Red Hat, CN=node1"));
        assert!(c.tls.ca_pem.unwrap().contains("CERTIFICATE-----\nABC\n"));
        assert_eq!(c.title.as_deref(), Some("vm1"));
        assert!(Config::from_vv_str("[virt-viewer]\nhost=h\nport=abc\n").is_err());
        assert!(Config::from_vv_str("[virt-viewer]\nhost=h\nport=-1\n").is_err());
    }
}
