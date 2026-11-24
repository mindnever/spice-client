//! TCP / TLS byte streams.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::{Config, Error, Result, tls};

/// A connected socket, optionally wrapped in TLS.
#[derive(Debug)]
pub(crate) enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Opens new connections to the server, plain or TLS.
#[derive(Debug, Clone)]
pub(crate) struct Connector {
    host: String,
    port: Option<u16>,
    tls_port: Option<u16>,
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
}

impl Connector {
    pub(crate) fn new(config: &Config) -> Result<Self> {
        let tls = match config.tls_port {
            Some(_) => {
                let server_name = ServerName::try_from(config.host.clone())
                    .map_err(|e| Error::Config(format!("invalid host name {:?}: {e}", config.host)))?;
                Some((tls::client_config(&config.tls)?, server_name))
            }
            None => None,
        };
        Ok(Self { host: config.host.clone(), port: config.port, tls_port: config.tls_port, tls })
    }

    /// Whether channels should first be tried over TLS.
    pub(crate) fn prefers_tls(&self) -> bool {
        self.port.is_none()
    }

    pub(crate) fn can(&self, secure: bool) -> bool {
        if secure { self.tls_port.is_some() } else { self.port.is_some() }
    }

    pub(crate) async fn connect(&self, secure: bool) -> Result<Stream> {
        if secure {
            let port = self.tls_port.ok_or_else(|| Error::Config("no TLS port configured".into()))?;
            let (config, name) = self.tls.as_ref().expect("TLS config exists when tls_port is set");
            let tcp = self.tcp(port).await?;
            let tls = TlsConnector::from(config.clone())
                .connect(name.clone(), tcp)
                .await
                .map_err(|e| Error::Tls(e.to_string()))?;
            Ok(Stream::Tls(Box::new(tls)))
        } else {
            let port = self.port.ok_or_else(|| Error::Config("no plain port configured".into()))?;
            Ok(Stream::Plain(self.tcp(port).await?))
        }
    }

    async fn tcp(&self, port: u16) -> Result<TcpStream> {
        let stream = TcpStream::connect((self.host.as_str(), port)).await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}
