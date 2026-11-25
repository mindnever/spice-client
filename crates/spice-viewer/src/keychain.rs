//! Saved passwords in the platform credential store (macOS Keychain,
//! Windows Credential Manager, Secret Service on Linux).

use spice_session::Config;
use tracing::{debug, warn};

const SERVICE: &str = "spice-viewer";

/// The credential-store account for a server: `host:port`.
pub fn account(config: &Config) -> String {
    let port = config.port.or(config.tls_port).unwrap_or_default();
    format!("{}:{port}", config.host)
}

fn entry(account: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, account).map_err(|e| warn!("credential store unavailable: {e}")).ok()
}

/// The saved password for `account`, if any.
pub fn load(account: &str) -> Option<String> {
    match entry(account)?.get_password() {
        Ok(pw) => Some(pw),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            warn!("reading saved password: {e}");
            None
        }
    }
}

pub fn store(account: &str, password: &str) {
    if let Some(entry) = entry(account) {
        match entry.set_password(password) {
            Ok(()) => debug!(account, "password saved"),
            Err(e) => warn!("saving password: {e}"),
        }
    }
}

pub fn forget(account: &str) {
    if let Some(entry) = entry(account) {
        match entry.delete_credential() {
            Ok(()) => debug!(account, "saved password removed"),
            Err(keyring::Error::NoEntry) => {}
            Err(e) => warn!("removing saved password: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes to the real credential store: `cargo test -- --ignored keychain`.
    #[test]
    #[ignore = "uses the real platform credential store"]
    fn keychain_round_trip() {
        let account = "spice-viewer-test:0";
        forget(account);
        assert_eq!(load(account), None);
        store(account, "pässword");
        assert_eq!(load(account).as_deref(), Some("pässword"));
        store(account, "second");
        assert_eq!(load(account).as_deref(), Some("second"));
        forget(account);
        assert_eq!(load(account), None);
    }

    #[test]
    fn account_prefers_plain_port() {
        let config = Config { host: "h".into(), port: Some(5900), tls_port: Some(5901), ..Default::default() };
        assert_eq!(account(&config), "h:5900");
        let tls_only = Config { port: None, ..config };
        assert_eq!(account(&tls_only), "h:5901");
    }
}
