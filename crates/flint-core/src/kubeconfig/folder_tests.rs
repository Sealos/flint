//! UP-06 for a folder in `kubeconfig_paths`: which files count, in which order, and what a load
//! says of the rest.

use std::os::unix::fs::PermissionsExt as _;

use super::super::{FileRead, listed_files, load, load_folders, open_nonblocking, read_config};
use super::*;
use crate::recheck::ContextHistory;

/// A kubeconfig giving `context` the server `https://<server>`.
fn config(context: &str, server: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: {context}-c\n  cluster:\n    \
         server: https://{server}\nusers:\n- name: {context}-u\n  user:\n    token: t\n\
         contexts:\n- name: {context}\n  context:\n    cluster: {context}-c\n    \
         user: {context}-u\n"
    )
}

struct Folder(tempfile::TempDir);

impl Folder {
    fn with(files: &[(&str, &str)]) -> Self {
        let folder = Folder(tempfile::tempdir().unwrap());
        for (name, body) in files {
            folder.write(name, body);
        }
        folder
    }

    fn path(&self) -> PathBuf {
        self.0.path().to_path_buf()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.file(name), body).unwrap();
    }

    fn load(&self) -> LoadedKubeconfig {
        load_folders(&[self.path()], &[], &HashSet::new())
    }

    fn read(&self) -> FileRead {
        FileRead::of(&[self.path()], load)
    }
}

fn server<'a>(loaded: &'a LoadedKubeconfig, context: &str) -> Option<&'a str> {
    loaded.context(context)?.server.as_deref()
}

fn failed(loaded: &LoadedKubeconfig) -> Vec<&Path> {
    loaded.errors.iter().map(|(p, _)| p.as_path()).collect()
}

/// What `history` makes of `read`, as a load of it would be recorded.
fn record(history: &mut ContextHistory, read: FileRead) -> LoadedKubeconfig {
    assert!(read.consistent);
    let mut loaded = read.loaded;
    history.fail_unknown(&mut loaded, &read.blank);
    history.record(&loaded);
    loaded
}

#[test]
fn the_first_file_by_name_wins_a_context() {
    // Written in another order than their names, which are compared byte by byte.
    let folder = Folder::with(&[
        ("b.yaml", &config("dev", "b")),
        ("2", &config("numbers", "two")),
        ("a.yaml", &config("dev", "a")),
        ("10", &config("numbers", "ten")),
        ("C.yaml", &config("dev", "upper-c")),
    ]);
    let loaded = folder.load();
    assert_eq!(server(&loaded, "dev"), Some("https://upper-c"));
    assert_eq!(server(&loaded, "numbers"), Some("https://ten"));
    let names: Vec<_> = loaded.paths[1..]
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names, ["10", "2", "C.yaml", "a.yaml", "b.yaml"]);
    assert!(loaded.shadowed.iter().any(|s| s.name == "dev"));
}

#[test]
fn a_file_listed_by_itself_keeps_its_place() {
    let folder = Folder::with(&[
        ("a.yaml", &config("dev", "a")),
        ("b.yaml", &config("dev", "b")),
    ]);
    let first = [folder.file("b.yaml"), folder.path()];
    let loaded = load_folders(&first, &[], &HashSet::new());
    assert_eq!(server(&loaded, "dev"), Some("https://b"));
    assert_eq!(
        loaded.paths,
        [folder.file("b.yaml"), folder.path(), folder.file("a.yaml")]
    );
}

#[test]
fn hidden_files_leftovers_and_subfolders_are_left_out() {
    let body = config("dev", "leftover");
    let folder = Folder::with(&[
        (".hidden", &body),
        (".a.yaml.swp", &body),
        ("a.yaml~", &body),
        ("#a.yaml#", &body),
        ("a.yaml.BAK", &body),
        ("a.yaml.lock", &body),
        ("a.yaml.tmp", &body),
        ("README.md", &body),
        ("z.yaml", &config("dev", "z")),
    ]);
    std::fs::create_dir(folder.file("archive")).unwrap();
    std::fs::write(folder.file("archive").join("a.yaml"), &body).unwrap();
    let loaded = folder.load();
    assert_eq!(server(&loaded, "dev"), Some("https://z"));
    assert_eq!(loaded.paths, [folder.path(), folder.file("z.yaml")]);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
}

#[test]
fn a_file_that_is_no_kubeconfig_is_skipped_and_holds_nothing_back() {
    let folder = Folder::with(&[
        (
            "1-notes.txt",
            "Clusters of the team\nask before you write\n",
        ),
        (
            "2-deploy.yaml",
            "apiVersion: v1\nkind: ConfigMap\ndata: {}\n",
        ),
        ("3-broken.yaml", "kind: ConfigMap\ndata: [oops\n"),
        ("dev.yaml", &config("dev", "dev")),
    ]);
    std::fs::write(folder.file("4-image"), [0x89, b'P', b'N', b'G', 0xFF, 0]).unwrap();
    std::fs::write(folder.file("5-empty"), "").unwrap();

    let mut history = ContextHistory::default();
    let loaded = record(&mut history, folder.read());
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    assert!(!history.provisional("dev"));
    let mut skipped: Vec<_> = loaded.skipped.iter().map(|f| f.path.clone()).collect();
    skipped.sort();
    let names = ["1-notes.txt", "2-deploy.yaml", "3-broken.yaml", "4-image"];
    assert_eq!(skipped, names.map(|name| folder.file(name)));
}

#[test]
fn a_damaged_kubeconfig_is_a_failed_file() {
    let whole = config("dev", "a");
    let folder = Folder::with(&[("b.yaml", &config("dev", "b"))]);
    // Wherever a writer stopped, a file that does not parse is not taken for something else.
    for cut in 1..whole.len() {
        folder.write("a.yaml", &whole[..cut]);
        let loaded = folder.load();
        let unparsed = kube::config::Kubeconfig::from_yaml(&whole[..cut]).is_err();
        assert_eq!(
            failed(&loaded).len(),
            usize::from(unparsed),
            "{:?}",
            &whole[..cut]
        );
    }
    let merge_conflict = format!("<<<<<<< HEAD\n{whole}=======\n");
    let json = "{\"apiVersion\":\"v1\",\"ki";
    let json_whole = "{\"kind\": \"Config\", \"contexts\": [}";
    for body in [merge_conflict.as_str(), json, json_whole] {
        folder.write("a.yaml", body);
        assert_eq!(failed(&folder.load()), [folder.file("a.yaml")], "{body}");
    }
    // Cut inside a character of a UTF-16 file.
    std::fs::write(folder.file("a.yaml"), [0xFF, 0xFE, b'a']).unwrap();
    assert_eq!(failed(&folder.load()), [folder.file("a.yaml")]);
}

// A failed file holds the clusters of the files after it, in the folder and in the list, and
// none before it, as one listed by itself does.
#[test]
fn a_failed_file_holds_back_only_what_ranks_after_it() {
    let folder = Folder::with(&[
        ("a.yaml", &config("before", "a")),
        ("b.yaml", "clusters: [oops"),
        ("c.yaml", &config("after", "c")),
    ]);
    let later = Folder::with(&[("config", &config("later", "l"))]);
    let paths = [folder.path(), later.file("config")];
    let mut history = ContextHistory::default();
    let loaded = record(&mut history, FileRead::of(&paths, load));
    assert_eq!(failed(&loaded), [folder.file("b.yaml")]);
    assert!(!history.provisional("before"));
    assert!(history.provisional("after") && history.provisional("later"));
}

// The place a deleted file had in its folder says what may still define its context.
#[test]
fn a_deleted_file_is_masked_only_by_a_failed_file_before_it() {
    let folder = Folder::with(&[("b.yaml", &config("b", "b")), ("d.yaml", &config("d", "d"))]);
    let mut history = ContextHistory::default();
    record(&mut history, folder.read());
    folder.write("c.yaml", "clusters: [oops");
    std::fs::remove_file(folder.file("b.yaml")).unwrap();
    std::fs::remove_file(folder.file("d.yaml")).unwrap();
    record(&mut history, folder.read());
    assert!(history.removed("b"), "`c.yaml` ranks after it");
    assert!(!history.removed("d"), "`c.yaml` may define it");
}

#[test]
fn a_folder_that_is_gone_or_cannot_be_listed_keeps_its_clusters_unknown() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("clusters");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("dev.yaml"), config("dev", "dev")).unwrap();
    let paths = [folder.clone()];
    let mut history = ContextHistory::default();
    record(&mut history, FileRead::of(&paths, load));
    let pin = history.pin("dev", Some("https://dev"));
    assert!(history.definition_holds("dev", &pin));

    let away = root.path().join("away");
    std::fs::rename(&folder, &away).unwrap();
    // Read more than once: it stays so.
    for _ in 0..2 {
        let loaded = record(&mut history, FileRead::of(&paths, load));
        assert_eq!(failed(&loaded), [folder.as_path()]);
        assert!(!history.removed("dev") && history.provisional("dev"));
        assert!(history.defined_in_failed("dev", &Ranks::of(&loaded)));
    }
    std::fs::rename(&away, &folder).unwrap();

    let mode = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o000);
    let read = FileRead::of(&paths, load);
    mode(0o700);
    let loaded = record(&mut history, read);
    assert_eq!(failed(&loaded), [folder.as_path()]);
    assert!(!history.removed("dev") && history.provisional("dev"));

    record(&mut history, FileRead::of(&paths, load));
    assert!(history.definition_holds("dev", &pin), "back as it was");
}

// With nothing known of it, a missing folder is a missing file.
#[test]
fn a_folder_that_never_was_there_is_no_error() {
    let root = tempfile::tempdir().unwrap();
    let read = FileRead::of(&[root.path().join("clusters")], load);
    let loaded = record(&mut ContextHistory::default(), read);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
}

#[test]
fn a_file_that_gave_a_cluster_and_turned_into_something_else_fails() {
    let folder = Folder::with(&[
        ("a.yaml", &config("dev", "a")),
        ("b.yaml", &config("dev", "b")),
    ]);
    let mut history = ContextHistory::default();
    record(&mut history, folder.read());
    folder.write("a.yaml", "just some words\n");
    let loaded = record(&mut history, folder.read());
    assert_eq!(failed(&loaded), [folder.file("a.yaml")]);
    assert!(loaded.skipped.is_empty(), "named once");
    assert!(history.provisional("dev"), "`b.yaml` shows as a fallback");

    std::fs::remove_file(folder.file("a.yaml")).unwrap();
    std::fs::create_dir(folder.file("a.yaml")).unwrap();
    let loaded = record(&mut history, folder.read());
    assert_eq!(failed(&loaded), [folder.file("a.yaml")]);
    assert!(history.provisional("dev"));
}

#[test]
fn a_folder_over_a_limit_is_not_read_and_says_so() {
    let folder = Folder::with(&[]);
    for index in 0..MAX_ENTRIES {
        folder.write(&format!("{index:04}"), "");
    }
    folder.write(".hidden", "");
    assert!(folder.load().errors.is_empty(), "exactly the limit");
    folder.write("zzz", &config("dev", "dev"));
    let loaded = folder.load();
    assert_eq!(failed(&loaded), [folder.path()]);
    assert!(loaded.errors[0].1.contains("more than 500 files"));
    assert!(loaded.contexts.is_empty());
}

#[test]
fn a_file_over_the_size_limit_fails_alone() {
    let folder = Folder::with(&[
        ("a.yaml", &config("before", "a")),
        ("c.yaml", &config("after", "c")),
    ]);
    let large = std::fs::File::create(folder.file("b.yaml")).unwrap();
    large.set_len(MAX_FILE_BYTES + 1).unwrap();
    let mut history = ContextHistory::default();
    let loaded = record(&mut history, folder.read());
    assert_eq!(failed(&loaded), [folder.file("b.yaml")]);
    assert!(loaded.errors[0].1.contains("larger than 4 MiB"));
    assert!(!history.provisional("before"));
    assert!(history.provisional("after"), "it may define this one");
}

// The size is checked again on the bytes: a file can grow after it was listed.
#[test]
fn a_file_that_grew_past_the_limit_is_not_read_whole() {
    let folder = Folder::with(&[("a.yaml", &config("dev", "a"))]);
    let path = folder.file("a.yaml");
    let open = || open_nonblocking(&path).unwrap();
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(InputFile::from_open(&path, open(), size).held_still());
    assert!(!InputFile::from_open(&path, open(), size - 1).held_still());

    let grown = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    grown.set_len(MAX_FILE_BYTES + 1).unwrap();
    let limited = HashSet::from([path.clone()]);
    let read = with_limited(&limited, || read_config(&path).map(drop));
    assert_eq!(read, Err(too_large()));
    let listed_alone = read_config(&path).map(drop);
    assert_ne!(listed_alone, Err(too_large()), "no limit of its own");
}

#[test]
fn the_files_behind_a_folder_are_listed_in_its_place() {
    let folder = Folder::with(&[("b.yaml", ""), ("a.yaml", ""), (".hidden", "")]);
    let files = listed_files(&[PathBuf::from("/first"), folder.path()], &[]);
    assert_eq!(
        files,
        [
            PathBuf::from("/first"),
            folder.file("a.yaml"),
            folder.file("b.yaml")
        ]
    );
}

#[test]
fn files_over_the_limit_together_fail_the_folder() {
    let folder = Folder::with(&[]);
    for index in 0..=MAX_FOLDER_BYTES / MAX_FILE_BYTES {
        let file = std::fs::File::create(folder.file(&index.to_string())).unwrap();
        file.set_len(MAX_FILE_BYTES).unwrap();
    }
    let loaded = folder.load();
    assert_eq!(failed(&loaded), [folder.path()]);
    assert!(loaded.errors[0].1.contains("larger than 32 MiB together"));
}

// `kubectl` refuses a folder in `KUBECONFIG`, and so does Flint.
#[test]
fn a_folder_named_by_kubeconfig_stays_refused() {
    let folder = Folder::with(&[("dev.yaml", &config("dev", "dev"))]);
    let paths = [folder.path()];
    let loaded = load_folders(&paths, &paths, &HashSet::new());
    assert_eq!(failed(&loaded), [folder.path()]);
    assert!(loaded.contexts.is_empty());
}

#[test]
fn links_in_a_folder_are_followed_and_a_pipe_is_not_opened() {
    let elsewhere = Folder::with(&[("target", &config("dev", "linked"))]);
    let folder = Folder::with(&[]);
    std::os::unix::fs::symlink(elsewhere.file("target"), folder.file("dev")).unwrap();
    std::os::unix::fs::symlink("nowhere", folder.file("gone")).unwrap();
    let pipe = std::ffi::CString::new(folder.file("pipe").to_str().unwrap()).unwrap();
    // SAFETY: `pipe` is a valid NUL-terminated path for the duration of the call.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);

    let read = folder.read();
    assert_eq!(server(&read.loaded, "dev"), Some("https://linked"));
    assert!(read.loaded.errors.is_empty(), "{:?}", read.loaded.errors);
    // A link without its target is named as missing, as a listed one is; plain files are not.
    assert_eq!(
        read.exist,
        [(folder.path(), true), (folder.file("gone"), false)]
    );
    assert_eq!(
        links(&folder.path()),
        [folder.file("dev"), folder.file("gone")]
    );
}

// A file that appears during a read may win a name, so the read is no state the folder was in.
#[test]
fn a_file_that_appears_during_a_read_makes_it_inconsistent() {
    fn load_then_add(paths: &[PathBuf]) -> LoadedKubeconfig {
        let loaded = load(paths);
        std::fs::write(paths[0].with_file_name("a.yaml"), config("dev", "a")).unwrap();
        loaded
    }
    fn load_then_leave_a_swap_file(paths: &[PathBuf]) -> LoadedKubeconfig {
        let loaded = load(paths);
        std::fs::write(paths[0].with_file_name(".b.yaml.swp"), "").unwrap();
        loaded
    }
    let folder = Folder::with(&[("b.yaml", &config("dev", "b"))]);
    let paths = [folder.path()];
    assert!(FileRead::of(&paths, load_then_leave_a_swap_file).consistent);
    let read = FileRead::of(&paths, load_then_add);
    assert!(!read.consistent);
    assert_eq!(read.held_still, 1, "only the folder itself");
}

// A read that did not finish names the folder, not every file it had.
#[test]
fn a_stalled_read_fails_the_folder_with_its_files() {
    let folder = Folder::with(&[("dev.yaml", &config("dev", "dev"))]);
    let mut history = ContextHistory::default();
    let last = record(&mut history, folder.read());
    let mut stalled = FileRead::stalled(&[folder.path()]);
    stalled.keep_undecided(last.paths.iter());
    assert_eq!(failed(&stalled.loaded), [folder.path()]);
    history.fail_unknown(&mut stalled.loaded, &[]);
    history.record(&stalled.loaded);
    assert!(!history.removed("dev") && history.provisional("dev"));
}
