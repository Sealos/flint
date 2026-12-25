//! The crypto provider of the TLS connections Flint sets up itself.

use std::sync::Arc;

use kube::client::ConfigExt as _;
use rustls::crypto::CryptoProvider;

/// The provider kube's own client uses for clusters: rustls's *ring* provider, the only one
/// Flint's dependencies enable. rustls deprecated its constructor (0.23.48) without another way
/// to name it, so it is taken from a TLS config kube built. That config connects to nothing.
pub fn crypto_provider() -> Result<Arc<CryptoProvider>, kube::Error> {
    let mut config = kube::Config::new(http::Uri::from_static("https://localhost"));
    // No CA at all, so the machine's trust store is not read.
    config.root_cert = Some(Vec::new());
    Ok(Arc::clone(config.rustls_client_config()?.crypto_provider()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::crypto::ring;

    // A dependency that turned on another rustls provider would change it without a word here.
    #[test]
    fn the_provider_is_ring_with_its_defaults() {
        let provider = crypto_provider().unwrap();
        assert_eq!(format!("{:?}", provider.key_provider), "Ring");
        assert_eq!(format!("{:?}", provider.secure_random), "Ring");
        assert_eq!(provider.cipher_suites, ring::DEFAULT_CIPHER_SUITES);
        let names = |groups: &[&'static dyn rustls::crypto::SupportedKxGroup]| {
            groups.iter().map(|g| g.name()).collect::<Vec<_>>()
        };
        assert_eq!(names(&provider.kx_groups), names(ring::DEFAULT_KX_GROUPS));
    }
}
