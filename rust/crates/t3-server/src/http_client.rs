//! Outgoing HTTP clients.

use std::sync::OnceLock;

/// `reqwest::Client::builder()`, usable on a machine without CA certificates. reqwest refuses to
/// build any client there, even one that only speaks plain HTTP; this one trusts nobody instead,
/// so an `https:` request fails as an ordinary untrusted-certificate error.
pub fn builder() -> reqwest::ClientBuilder {
    static HAS_ROOTS: OnceLock<bool> = OnceLock::new();
    let builder = reqwest::Client::builder();
    if *HAS_ROOTS.get_or_init(|| reqwest::Client::builder().build().is_ok()) {
        builder
    } else {
        builder.tls_certs_only([])
    }
}
