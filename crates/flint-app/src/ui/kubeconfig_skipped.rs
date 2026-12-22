//! The sidebar's quiet line about files in a kubeconfig folder that are something else.

use std::path::PathBuf;

use flint_core::display;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

/// How many files the line and its tooltip name before they only count.
const NAMED: usize = 3;
const NAMED_IN_TOOLTIP: usize = 20;

/// `items` joined by `separator`, the first `most` of them, and how many more there are.
fn joined(items: impl Iterator<Item = String>, most: usize, separator: &str) -> String {
    let items: Vec<String> = items.collect();
    let mut text = items[..items.len().min(most)].join(separator);
    if items.len() > most {
        text.push_str(&format!("{separator}and {} more", items.len() - most));
    }
    text
}

/// The line, naming the first files.
fn line(skipped: &[PathBuf]) -> Option<String> {
    let names = skipped.iter().map(|path| display::file_name(path));
    (!skipped.is_empty())
        .then(|| format!("Skipped, not a kubeconfig: {}", joined(names, NAMED, ", ")))
}

/// The line for the sidebar, or nothing while no file was skipped.
pub(super) fn note(skipped: &[PathBuf], theme: &Theme) -> Option<impl IntoElement + use<>> {
    let text = line(skipped)?;
    let paths = skipped.iter().map(|path| path.display().to_string());
    let detail = joined(paths, NAMED_IN_TOOLTIP, "\n");
    Some(
        div()
            .id("kubeconfig-skipped")
            .aria_label(text.clone())
            .aria_description(detail.clone())
            .px_2()
            .pt_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(text)
            .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
            .test_support(),
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::line;

    #[test]
    fn the_line_names_a_few_files_and_counts_the_rest() {
        let files = |names: &[&str]| -> Vec<PathBuf> {
            names.iter().map(|n| PathBuf::from("/k").join(n)).collect()
        };
        assert_eq!(line(&[]), None);
        assert_eq!(
            line(&files(&["notes.txt"])).as_deref(),
            Some("Skipped, not a kubeconfig: notes.txt")
        );
        assert_eq!(
            line(&files(&["a", "b", "c", "d", "e"])).as_deref(),
            Some("Skipped, not a kubeconfig: a, b, c, and 2 more")
        );
    }
}
