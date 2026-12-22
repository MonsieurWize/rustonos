//! Shared HTTPS-capable HTTP agent for Navidrome API calls, cover art and remote streams.

use std::sync::Arc;
use std::time::Duration;

use ureq_tls::tls::{TlsConfig, TlsProvider};

/// Builds a ureq agent with rustls (`ring`) so both `http://` and `https://` Navidrome servers
/// work. Status codes are returned as normal responses; callers turn 4xx/5xx into their own
/// messages.
pub fn agent(timeout: Option<Duration>, per_read: Option<Duration>) -> ureq_tls::Agent {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = ureq_tls::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(6)))
        .timeout_global(timeout)
        .timeout_per_read(per_read)
        .http_status_as_error(false)
        .build();
    config.new_agent()
}
