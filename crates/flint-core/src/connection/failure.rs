//! What kind of thing went wrong when a connection failed, for a title, a badge and the way on.
//! It is taken from the typed error, never from its text.

use crate::api_error::{Tls, Transport};
use crate::cluster::ClusterError;

/// Why a cluster is not connected, as far as what to do next differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureKind {
    /// The program that signs in is not installed, or not on Flint's `PATH`.
    SignInProgramMissing,
    /// The sign-in failed, or the server refused its credential.
    SignIn,
    /// Nothing usable answered at the server's address.
    Unreachable,
    /// The connection could not be made through its proxy.
    Proxy,
    /// The server was reached, but no trusted TLS connection was made.
    Tls,
    /// Anything else, a cancelled attempt included: nothing more is known.
    #[default]
    Other,
}

impl FailureKind {
    pub(crate) fn of(error: &ClusterError) -> Self {
        match error {
            ClusterError::ExecPluginNotFound { .. } => Self::SignInProgramMissing,
            ClusterError::ExecPlugin { .. }
            | ClusterError::SignIn(_)
            | ClusterError::Http { code: 401, .. }
            | ClusterError::Timeout {
                signing_in: true, ..
            } => Self::SignIn,
            // 502 and 504 come from a gateway that could not reach the server itself.
            ClusterError::Timeout { .. }
            | ClusterError::Http {
                code: 502 | 504, ..
            } => Self::Unreachable,
            ClusterError::ProxySettingUnknown | ClusterError::ProxyRoute { .. } => Self::Proxy,
            ClusterError::Transport { problem, .. } => match problem {
                Transport::Proxy(_) => Self::Proxy,
                Transport::Tls(Tls::ClientCertificateRejected) => Self::SignIn,
                Transport::Tls(_) => Self::Tls,
                Transport::Refused
                | Transport::Unresolved
                | Transport::Reset
                | Transport::Dropped
                | Transport::Unreachable => Self::Unreachable,
            },
            ClusterError::UnknownContext(_)
            | ClusterError::Config { .. }
            | ClusterError::Kube(_)
            | ClusterError::Api(_)
            | ClusterError::Http { .. } => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_error::ProxyFailure;
    use crate::cluster::PluginProblem;

    // covers UP-04: the kind follows the typed error, and stays with the text that is shown.
    #[test]
    fn each_failure_is_told_by_its_kind() {
        let transport = |problem| ClusterError::Transport {
            problem,
            server: None,
        };
        let http = |code| ClusterError::Http { code, server: None };
        let timeout = |signing_in| ClusterError::Timeout {
            after: None,
            server: None,
            has_exec_plugin: true,
            exec_command: Some("aws".into()),
            signing_in,
        };
        let plugin = |problem| ClusterError::ExecPlugin {
            command: None,
            problem,
        };
        for (error, kind) in [
            (
                ClusterError::ExecPluginNotFound { command: None },
                FailureKind::SignInProgramMissing,
            ),
            (plugin(PluginProblem::NotExecutable), FailureKind::SignIn),
            (ClusterError::SignIn("exited".into()), FailureKind::SignIn),
            (http(401), FailureKind::SignIn),
            (timeout(true), FailureKind::SignIn),
            // The plugin had answered, so the server was slow.
            (timeout(false), FailureKind::Unreachable),
            (transport(Transport::Refused), FailureKind::Unreachable),
            (transport(Transport::Unresolved), FailureKind::Unreachable),
            (http(502), FailureKind::Unreachable),
            (
                transport(Transport::Proxy(ProxyFailure::AuthRequired)),
                FailureKind::Proxy,
            ),
            (ClusterError::ProxySettingUnknown, FailureKind::Proxy),
            (transport(Transport::Tls(Tls::Expired)), FailureKind::Tls),
            (
                transport(Transport::Tls(Tls::ClientCertificateRejected)),
                FailureKind::SignIn,
            ),
            // The server answered: it was reached, and its refusal is no failed sign-in.
            (http(403), FailureKind::Other),
            (http(503), FailureKind::Other),
            // The text says one thing, the type another: the type counts.
            (
                ClusterError::Kube("exec auth plugin not found on PATH".into()),
                FailureKind::Other,
            ),
        ] {
            assert_eq!(FailureKind::of(&error), kind, "{error:?}");
            assert_eq!(error.summary().kind(), kind, "{error:?}");
        }
    }
}
