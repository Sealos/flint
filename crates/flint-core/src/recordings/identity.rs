//! The identity a recording belongs to: a keyed digest of a context's whole connection definition.

use kube::config::Kubeconfig;
use secrecy::ExposeSecret as _;

use crate::keyfile::DigestKey;
use crate::kubeconfig::definition::ContextDefinition;

/// Keeps these digests apart from any other made with the same key.
const LABEL: &[u8] = b"flint-recording-identity\0";

/// Adds `part` to `message`, length first, so two parts can never read as one.
fn push_part(message: &mut Vec<u8>, part: &[u8]) {
    message.extend_from_slice(&(part.len() as u64).to_be_bytes());
    message.extend_from_slice(part);
}

/// What a connection was made with, hashed: the context, its cluster and user entries, and the
/// TLS material the prepared client uses, as SHA-256. It holds no credential, so a connection
/// keeps it for as long as it lives, and a recording asks for it with every client it uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IdentityMaterial([u8; 32]);

impl std::fmt::Debug for IdentityMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IdentityMaterial(..)")
    }
}

impl IdentityMaterial {
    /// The material of `context` in `kubeconfig` as connected through `prepared`, the config its
    /// client is built from after any exec plugin ran, so a rotated certificate is other
    /// material. `None` when the context, its cluster entry or its server is missing, or
    /// `prepared` still names a file instead of the bytes in use: such a connection cannot be
    /// recorded. Pass the kubeconfig the client was built from, never a provisional one.
    pub fn of(kubeconfig: &Kubeconfig, context: &str, prepared: &kube::Config) -> Option<Self> {
        let definition = ContextDefinition::find(kubeconfig, context)?;
        let auth = &prepared.auth_info;
        if !definition.has_server()
            || prepared.root_cert_file.is_some()
            || (auth.client_certificate.is_some() && auth.client_certificate_data.is_none())
            || (auth.client_key.is_some() && auth.client_key_data.is_none())
        {
            return None;
        }
        let mut message = LABEL.to_vec();
        push_part(&mut message, definition.canonical_json()?.as_bytes());
        let roots = prepared.root_cert.as_deref().unwrap_or_default();
        message.extend_from_slice(&(roots.len() as u64).to_be_bytes());
        for root in roots {
            push_part(&mut message, root);
        }
        let certificate = auth.client_certificate_data.as_deref().unwrap_or_default();
        push_part(&mut message, certificate.as_bytes());
        let key = auth.client_key_data.as_ref();
        push_part(
            &mut message,
            key.map_or("", |key| key.expose_secret()).as_bytes(),
        );
        let digest = ring::digest::digest(&ring::digest::SHA256, &message);
        message.fill(0);
        <[u8; 32]>::try_from(digest.as_ref())
            .ok()
            .map(IdentityMaterial)
    }

    #[cfg(test)]
    pub(crate) fn for_tests(byte: u8) -> Self {
        IdentityMaterial([byte; 32])
    }
}

/// One exact connection, as a keyed digest of its [`IdentityMaterial`]: any change to what it was
/// made with is another identity. The database holds no server URL, certificate or credential,
/// and nothing can be learned from it without the key file.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionIdentity([u8; 32]);

impl std::fmt::Debug for ConnectionIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConnectionIdentity(..)")
    }
}

impl ConnectionIdentity {
    /// The identity of a connection made with `material`. `None` without a key.
    pub fn from_material(keys: &DigestKey, material: &IdentityMaterial) -> Option<Self> {
        let mut message = LABEL.to_vec();
        message.extend_from_slice(&material.0);
        keys.digest(&message).map(ConnectionIdentity)
    }

    /// [`IdentityMaterial::of`], keyed.
    pub fn of(
        keys: &DigestKey,
        kubeconfig: &Kubeconfig,
        context: &str,
        prepared: &kube::Config,
    ) -> Option<Self> {
        Self::from_material(keys, &IdentityMaterial::of(kubeconfig, context, prepared)?)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_tests(byte: u8) -> Self {
        ConnectionIdentity([byte; 32])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kubeconfig(server: &str, token: &str) -> Kubeconfig {
        let text = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: {server}\n\
             users:\n- name: u\n  user:\n    token: {token}\ncontexts:\n- name: dev\n  context:\n    \
             cluster: c\n    user: u\n"
        );
        Kubeconfig::from_yaml(&text).unwrap()
    }

    fn keys() -> DigestKey {
        DigestKey::with_secret(&[7; 32])
    }

    /// A prepared config holding this TLS material, as a client is built from.
    fn prepared(root: &[u8], certificate: &str, key: &str) -> kube::Config {
        let mut config = kube::Config::new("https://a:6443".parse().unwrap());
        config.root_cert = Some(vec![root.to_vec()]);
        config.auth_info.client_certificate_data = Some(certificate.to_owned());
        config.auth_info.client_key_data = Some(key.to_owned().into());
        config
    }

    fn plain() -> kube::Config {
        prepared(b"ca", "cert", "key")
    }

    fn identity(config: &Kubeconfig, tls: &kube::Config) -> ConnectionIdentity {
        ConnectionIdentity::of(&keys(), config, "dev", tls).unwrap()
    }

    #[test]
    fn the_same_definition_keeps_its_identity() {
        let a = identity(&kubeconfig("https://a:6443", "t"), &plain());
        let b = identity(&kubeconfig("https://a:6443", "t"), &plain());
        assert_eq!(a, b);
    }

    #[test]
    fn an_identity_keeps_its_digest() {
        let id = ConnectionIdentity::from_material(&keys(), &IdentityMaterial::for_tests(1));
        assert_eq!(
            id.unwrap().0,
            [
                0x9f, 0xa0, 0xb3, 0x75, 0x78, 0xff, 0xfe, 0x05, 0x21, 0x67, 0x9e, 0xf4, 0xb1, 0x95,
                0xfa, 0x91, 0xbb, 0xe0, 0x19, 0xdc, 0x64, 0xb2, 0x91, 0x19, 0x94, 0x50, 0x46, 0x76,
                0x9f, 0x39, 0x60, 0xa2,
            ]
        );
    }

    #[test]
    fn the_identity_is_the_keyed_material() {
        let config = kubeconfig("https://a:6443", "t");
        let material = IdentityMaterial::of(&config, "dev", &plain()).unwrap();
        assert_eq!(
            Some(identity(&config, &plain())),
            ConnectionIdentity::from_material(&keys(), &material)
        );
        assert!(ConnectionIdentity::from_material(&DigestKey::default(), &material).is_none());
    }

    #[test]
    fn an_incomplete_cluster_has_no_identity() {
        let mut config = kubeconfig("https://a:6443", "t");
        config.clusters[0].cluster.as_mut().unwrap().server = None;
        assert!(ConnectionIdentity::of(&keys(), &config, "dev", &plain()).is_none());
        config.clusters[0].cluster = None;
        assert!(ConnectionIdentity::of(&keys(), &config, "dev", &plain()).is_none());
        config.clusters.clear();
        assert!(ConnectionIdentity::of(&keys(), &config, "dev", &plain()).is_none());
        config.contexts[0].context = None;
        assert!(ConnectionIdentity::of(&keys(), &config, "dev", &plain()).is_none());
    }

    #[test]
    fn a_re_pointed_context_is_another_identity() {
        let a = identity(&kubeconfig("https://a:6443", "t"), &plain());
        let b = identity(&kubeconfig("https://b:6443", "t"), &plain());
        assert_ne!(a, b);
    }

    #[test]
    fn a_changed_user_is_another_identity() {
        let a = identity(&kubeconfig("https://a:6443", "t"), &plain());
        let b = identity(&kubeconfig("https://a:6443", "other"), &plain());
        assert_ne!(a, b);
    }

    #[test]
    fn rotated_tls_material_is_another_identity() {
        let config = kubeconfig("https://a:6443", "t");
        let before = identity(&config, &plain());
        for rotated in [
            prepared(b"new ca", "cert", "key"),
            prepared(b"ca", "new cert", "key"),
            prepared(b"ca", "cert", "new key"),
        ] {
            assert_ne!(identity(&config, &rotated), before);
        }
    }

    #[test]
    fn tls_parts_cannot_run_into_each_other() {
        let config = kubeconfig("https://a:6443", "t");
        assert_ne!(
            identity(&config, &prepared(b"ca", "ab", "c")),
            identity(&config, &prepared(b"ca", "a", "bc"))
        );
    }

    #[test]
    fn material_still_behind_a_path_has_no_identity() {
        let config = kubeconfig("https://a:6443", "t");
        let mut certificate = plain();
        certificate.auth_info.client_certificate_data = None;
        certificate.auth_info.client_certificate = Some("/client.crt".into());
        let mut key = plain();
        key.auth_info.client_key_data = None;
        key.auth_info.client_key = Some("/client.key".into());
        let mut root = plain();
        root.root_cert_file = Some("/ca.crt".into());
        for tls in [certificate, key, root] {
            assert!(ConnectionIdentity::of(&keys(), &config, "dev", &tls).is_none());
        }
    }

    #[test]
    fn no_key_or_no_context_has_no_identity() {
        let config = kubeconfig("https://a:6443", "t");
        let tls = plain();
        assert!(ConnectionIdentity::of(&DigestKey::default(), &config, "dev", &tls).is_none());
        assert!(ConnectionIdentity::of(&keys(), &config, "missing", &tls).is_none());
    }

    #[test]
    fn debug_shows_nothing_of_the_digest() {
        let id = ConnectionIdentity::for_tests(0xab);
        assert_eq!(format!("{id:?}"), "ConnectionIdentity(..)");
    }
}
