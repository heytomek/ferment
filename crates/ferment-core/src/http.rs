//! One shared HTTP client.
//!
//! TLS uses rustls with `rustls-platform-verifier`, which asks the operating
//! system to verify certificates. That trusts roots installed by an MDM
//! profile or a corporate proxy such as Netskope or Zscaler. Extra PEM bundles
//! named by the usual environment variables are merged on top, for proxies that
//! publish their root only as a file.

use anyhow::{Context as _, Result};
use std::time::Duration;

/// Environment variables that commonly name an extra CA bundle in corporate
/// setups. Every readable bundle is merged into the OS trust store.
const EXTRA_CA_ENV: [&str; 5] = [
    "HOMEBREW_CA_CERTIFICATES",
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

pub const USER_AGENT: &str = concat!("ferment/", env!("CARGO_PKG_VERSION"));

/// Build the client every network operation shares, so connections and TLS
/// sessions are reused across bottles from the same host.
pub fn client() -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(16)
        .tcp_nodelay(true);

    let mut extra = Vec::new();
    for var in EXTRA_CA_ENV {
        let Some(path) = std::env::var_os(var).filter(|value| !value.is_empty()) else {
            continue;
        };
        let Ok(pem) = std::fs::read(&path) else {
            continue;
        };
        match reqwest::Certificate::from_pem_bundle(&pem) {
            Ok(certs) => extra.extend(certs),
            Err(error) => {
                crate::ui::warn(&format!(
                    "{var}={} is not a PEM certificate bundle ({error}). Set {var} to a PEM file or unset it; the OS trust store is still used",
                    path.to_string_lossy()
                ));
            }
        }
    }
    if !extra.is_empty() {
        builder = builder.tls_certs_merge(extra);
    }
    builder
        .build()
        .context("create the HTTPS client (rustls with the OS certificate verifier)")
}
