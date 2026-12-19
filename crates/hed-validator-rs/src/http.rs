//! The crate's HTTP client, and the one place its TLS crypto provider is chosen.
//!
//! reqwest is built with `rustls-no-provider` (see `Cargo.toml`). It uses the process-default
//! rustls [`CryptoProvider`] and panics building a client if none is installed. Every request
//! this crate makes goes through [`get`], which installs ring first.

use reqwest::blocking::{Client, Response};
use rustls::crypto::CryptoProvider;

/// `reqwest::blocking::get`, with the crypto provider installed first.
pub(crate) fn get(url: &str) -> reqwest::Result<Response> {
    client()?.get(url).send()
}

/// Builds a client after making ring the process-default provider, unless the process already
/// has one: an application that installed its own keeps it.
fn client() -> reqwest::Result<Client> {
    if CryptoProvider::get_default().is_none() {
        // An `Err` means another thread installed one since the check, and reqwest uses that.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    Client::builder().build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// reqwest looks the provider up while building, so this panics if the install were
    /// dropped, or went to a rustls other than the one reqwest links.
    #[test]
    fn a_client_builds_with_ring_as_the_provider() {
        client().expect("the client builds");
        assert!(CryptoProvider::get_default().is_some());
    }
}
