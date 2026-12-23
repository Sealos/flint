//! What the main area says when no cluster is listed and a kubeconfig file could not be read. That
//! file may hold contexts, so nothing here says that none exists.

use std::path::{Path, PathBuf};

use flint_core::display;
use flint_core::redact::safe_error_summary;

use super::workspace::NoContextsText;

/// The files that could not be read, each with why. Only a sanitized summary of the error: a parse
/// error can quote the file, credentials included. A path under `home` starts with `~`.
pub(super) fn unreadable_text(errors: &[(PathBuf, String)], home: Option<&Path>) -> NoContextsText {
    let mut lines: Vec<String> = errors
        .iter()
        .map(|(path, error)| {
            let shown = match home.and_then(|home| path.strip_prefix(home).ok()) {
                Some(rest) => Path::new("~").join(rest),
                None => path.clone(),
            };
            let shown = display::single_line(&shown.display().to_string());
            format!("{shown}: {}", safe_error_summary(error))
        })
        .collect();
    let file = if errors.len() == 1 {
        "the file"
    } else {
        "the files"
    };
    lines.push(format!(
        "Fix {file}, and Flint reads {} again by itself.",
        if errors.len() == 1 { "it" } else { "them" }
    ));
    NoContextsText {
        title: "Could not read your kubeconfig",
        lines,
    }
}

/// The sidebar's line above the files searched, when no cluster is listed.
pub(super) fn none_listed_text(errors: &[(PathBuf, String)]) -> &'static str {
    if errors.is_empty() {
        "No contexts found in your kubeconfig files."
    } else {
        "No clusters listed: a kubeconfig file could not be read."
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::super::support_tests::{WAIT, open_window_over};
    use super::unreadable_text;

    // covers UP-02: each unreadable file is named with its error, and nothing says that no context
    // exists or that one should be made.
    #[test]
    fn unreadable_files_are_named_with_their_errors() {
        let errors = [
            (
                "/home/me/.kube/config".into(),
                "did not find expected node content".into(),
            ),
            (
                "/srv/kube/config".into(),
                "invalid type: string \"s3cret\"\n  token: hunter2".into(),
            ),
        ];
        let text = unreadable_text(&errors, Some("/home/me".as_ref()));
        assert_eq!(text.title, "Could not read your kubeconfig");
        assert_eq!(
            text.lines[0],
            "~/.kube/config: did not find expected node content"
        );
        assert!(text.lines[1].starts_with("/srv/kube/config: invalid type"));
        let all = text.lines.join("\n");
        for never in ["s3cret", "hunter2", "Create a context", "No contexts"] {
            assert!(!all.contains(never), "{all}");
        }
        assert!(all.ends_with("Fix the files, and Flint reads them again by itself."));
    }

    #[gpui_kit::test]
    async fn an_unreadable_kubeconfig_has_its_own_screen(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.yaml");
        std::fs::write(&broken, "apiVersion: v1\nclusters: [\n").unwrap();
        let (window, _workspace, model) = open_window_over(cx, dir.path(), vec![broken.clone()]);
        let loaded = model.clone();
        cx.wait_for(window, WAIT, move |_, cx| loaded.read(cx).loaded)
            .await;
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("main-no-contexts").label(),
                Some("Could not read your kubeconfig")
            );
            let first = window.find(("main-no-contexts-line", 0usize));
            let first = first.label().unwrap();
            assert!(first.contains("broken.yaml: "), "{first}");
            assert!(window.try_find("main-kubeconfig-paths").is_some());
            assert_eq!(
                window.find("kubeconfig-empty").label(),
                Some("No clusters listed: a kubeconfig file could not be read.")
            );
        })
        .unwrap();
    }
}
