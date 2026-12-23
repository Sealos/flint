//! How a cluster is reached, in words: which proxy its connection goes through and where that is
//! set, or that it goes directly. The core's shown form of the proxy ([`ContextInfo::shown_proxy`])
//! holds no user name and no password, and nothing else of its URL is used here.

use flint_core::kubeconfig::ContextInfo;
use flint_core::{ProxySource, display};

/// One line for the failed and connecting screens and the row's tooltip. None for a context with
/// no server, which is never connected.
pub(super) fn route_text(info: &ContextInfo) -> Option<String> {
    info.server.as_ref()?;
    let Some(proxy) = info.shown_proxy() else {
        return Some("Direct connection, no proxy".to_owned());
    };
    let set_in = match info.proxy_source {
        Some(ProxySource::UnreadableSettings) => {
            return Some("Proxy not known: settings.toml could not be read".to_owned());
        }
        Some(ProxySource::Kubeconfig) => " (from proxy-url in the kubeconfig)",
        Some(ProxySource::Settings) => " (from Flint's settings)",
        Some(ProxySource::Environment) => " (from HTTPS_PROXY)",
        None => "",
    };
    Some(format!("Via {}{set_in}", display::single_line(&proxy)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use flint_core::ProxySource;
    use flint_core::kubeconfig::{self, ContextInfo};

    use super::route_text;

    fn info(proxy: Option<(&str, ProxySource)>) -> ContextInfo {
        ContextInfo {
            name: "prod".into(),
            cluster: None,
            user: None,
            namespace: None,
            server: Some("https://prod.example:6443".into()),
            proxy_url: proxy.map(|(url, _)| url.to_owned()),
            proxy_source: proxy.map(|(_, source)| source),
            source: "/kubeconfig".into(),
        }
    }

    // covers UP-04: each place a proxy can be set is named, and so is no proxy at all.
    #[test]
    fn the_route_names_the_proxy_and_where_it_is_set() {
        let text = |proxy| route_text(&info(proxy)).unwrap();
        assert_eq!(text(None), "Direct connection, no proxy");
        for (source, set_in) in [
            (ProxySource::Kubeconfig, "proxy-url in the kubeconfig"),
            (ProxySource::Settings, "Flint's settings"),
            (ProxySource::Environment, "HTTPS_PROXY"),
        ] {
            assert_eq!(
                text(Some(("http://proxy.example:3128#00ff", source))),
                format!("Via http://proxy.example:3128 (from {set_in})")
            );
        }
        let unknown = text(Some((
            "the proxy setting of an unreadable settings.toml",
            ProxySource::UnreadableSettings,
        )));
        assert_eq!(unknown, "Proxy not known: settings.toml could not be read");
        let mut nowhere = info(None);
        nowhere.server = None;
        assert_eq!(route_text(&nowhere), None);
    }

    // covers UP-04: from a kubeconfig whose proxy URL holds a user and a password to the screen,
    // neither is shown.
    #[test]
    fn the_account_of_a_proxy_is_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubeconfig");
        std::fs::write(
            &path,
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: \
             https://prod.example:6443\n    proxy-url: http://jane:hunter2@proxy.example:3128\n\
             users: []\ncontexts:\n- name: prod\n  context: {cluster: c, user: u}\n",
        )
        .unwrap();
        let loaded = kubeconfig::load(&[Path::new(&path).to_owned()]);
        let text = route_text(&loaded.contexts[0]).unwrap();
        assert_eq!(
            text,
            "Via http://proxy.example:3128 (from proxy-url in the kubeconfig)"
        );
    }
}
