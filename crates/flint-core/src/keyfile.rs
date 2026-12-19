//! Random keys kept in files in Flint's config directory, and the keyed digests made with them.
//! Each purpose has a key file of its own (the proxy's route identity, a recording's connection
//! identity), so no key serves two. A digest under such a key lets a stored value be compared
//! without the stored value telling anything about what it was made from.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// A key for keyed digests (HMAC-SHA256). Cheap to clone. The default has no key, so no digests.
#[derive(Clone, Default)]
pub struct DigestKey {
    key: Option<ring::hmac::Key>,
}

impl std::fmt::Debug for DigestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestKey")
            .field("key", &self.key.as_ref().map(|_| "…"))
            .finish()
    }
}

impl DigestKey {
    /// A key of `secret`.
    pub fn with_secret(secret: &[u8]) -> Self {
        DigestKey {
            key: Some(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret)),
        }
    }

    /// HMAC-SHA256 of `message` under this key; none without a key. Callers prefix `message` with
    /// a label of their own, so a digest made for one purpose never equals one made for another.
    pub(crate) fn digest(&self, message: &[u8]) -> Option<[u8; 32]> {
        let tag = ring::hmac::sign(self.key.as_ref()?, message);
        <[u8; 32]>::try_from(tag.as_ref()).ok()
    }
}

/// The 32 bytes in `config_dir`'s key file `key_file`, made first if it is missing. Several
/// processes making it at once agree on one: each writes a file of its own and links it into
/// place, which fails if another got there first.
pub(crate) fn load_or_make_key(config_dir: &Path, key_file: &str) -> std::io::Result<[u8; 32]> {
    use ring::rand::SecureRandom as _;
    let path = config_dir.join(key_file);
    match read_key(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        read => return read,
    }
    std::fs::create_dir_all(config_dir)?;
    let rng = ring::rand::SystemRandom::new();
    let no_random = |_| std::io::Error::other("no random bytes from the system");
    let mut secret = [0u8; 32];
    rng.fill(&mut secret).map_err(no_random)?;
    // A random name: a draft a crashed process left behind can never be taken for this one.
    let mut name = [0u8; 16];
    rng.fill(&mut name).map_err(no_random)?;
    let draft = config_dir.join(format!(".{key_file}.{:032x}", u128::from_ne_bytes(name)));
    if link_key(&draft, &path, &secret)? {
        Ok(secret)
    } else {
        // Another process made it first: use theirs.
        read_key(&path)
    }
}

/// Writes `secret` whole to a new file at `draft` and links it to `path`: a reader never sees part
/// of a key, and a key already there is never replaced (then this returns false). Removes `draft`
/// only once this call has created it, so a file already at that name stays and is an error.
fn link_key(draft: &Path, path: &Path, secret: &[u8; 32]) -> std::io::Result<bool> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(OWNER_ONLY)
        .open(draft)?;
    let linked = file
        .write_all(secret)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::hard_link(draft, path));
    let _ = std::fs::remove_file(draft);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// A key file: exactly 32 bytes, made the owner's only if it is not.
pub(crate) fn read_key(path: &Path) -> std::io::Result<[u8; 32]> {
    let bytes = std::fs::read(path)?;
    let secret = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a key file is not 32 bytes",
        )
    })?;
    owner_only(path)?;
    Ok(secret)
}

/// Read and write for the owner only.
const OWNER_ONLY: u32 = 0o600;

/// Sets `path` to [`OWNER_ONLY`] unless it already is.
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o777 != OWNER_ONLY {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(OWNER_ONLY))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_FILE: &str = "test.key";

    // Processes that make the key at once agree on one, and leave no drafts behind.
    #[test]
    fn concurrent_first_uses_agree_on_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let keys: Vec<[u8; 32]> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| load_or_make_key(dir.path(), KEY_FILE).unwrap()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.windows(2).all(|w| w[0] == w[1]));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [KEY_FILE], "no drafts left behind");
    }

    // A draft a crashed process left behind neither stops the key being made nor is removed by a
    // call that did not create it.
    #[test]
    fn a_leftover_key_draft_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let leftover = dir
            .path()
            .join(format!(".{KEY_FILE}.{}.0", std::process::id()));
        std::fs::write(&leftover, b"left by a crash").unwrap();
        let key = dir.path().join(KEY_FILE);

        let error = link_key(&leftover, &key, &[1; 32]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&leftover).unwrap(), b"left by a crash");
        assert!(!key.exists());

        load_or_make_key(dir.path(), KEY_FILE).unwrap();
        assert_eq!(std::fs::read(&key).unwrap().len(), 32);
        assert_eq!(std::fs::read(&leftover).unwrap(), b"left by a crash");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    // A key file is the owner's only, including one written before with another mode.
    #[test]
    fn a_key_file_is_the_owners_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEY_FILE);
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let made = load_or_make_key(dir.path(), KEY_FILE).unwrap();
        assert_eq!(mode(), OWNER_ONLY);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_or_make_key(dir.path(), KEY_FILE).unwrap(), made);
        assert_eq!(mode(), OWNER_ONLY);
    }

    #[test]
    fn digests_need_a_key_and_depend_on_it() {
        assert_eq!(DigestKey::default().digest(b"x"), None);
        let a = DigestKey::with_secret(&[7; 32]);
        let b = DigestKey::with_secret(&[8; 32]);
        assert_eq!(a.digest(b"x"), a.digest(b"x"));
        assert_ne!(a.digest(b"x"), b.digest(b"x"));
        assert_ne!(a.digest(b"x"), a.digest(b"y"));
    }
}
