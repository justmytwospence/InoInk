//! Inoreader credential storage.
//!
//! The sign-in lives in `<data>/credentials.json`, outside the database and its backups. It is
//! written by `inoink-cli setup` (through `accounts`' transfer file) or by the Kobo's own setup
//! page. Kobo's onboard FAT storage has no meaningful file permissions, so anyone with the
//! device can read it: use an application registration you can revoke.

use crate::api::auth::{AppConfig, TokenStore, Tokens};
use crate::error::{Error, Redacted, Result};
use crate::util::random_hex;
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CREDENTIALS: &CStr = c"credentials.json";

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub scope: String,
    /// Inoreader user id; keys the database so accounts never mix.
    #[serde(default)]
    pub user_id: String,
    /// The account's name, for the Accounts screen.
    #[serde(default)]
    pub user_name: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &Redacted(&self.client_secret))
            .field("access_token", &Redacted(&self.access_token))
            .field("refresh_token", &Redacted(&self.refresh_token))
            .finish()
    }
}

impl Credentials {
    pub fn new(cfg: &AppConfig, t: &Tokens) -> Credentials {
        Credentials {
            client_id: cfg.client_id.clone(),
            client_secret: cfg.client_secret.clone(),
            redirect_uri: cfg.redirect_uri.clone(),
            access_token: t.access_token.clone(),
            refresh_token: t.refresh_token.clone(),
            expires_at: t.expires_at,
            scope: t.scope.clone(),
            user_id: String::new(),
            user_name: String::new(),
        }
    }

    pub fn app_config(&self) -> AppConfig {
        AppConfig::new(&self.client_id, &self.client_secret, &self.redirect_uri)
    }

    pub fn tokens(&self) -> Tokens {
        Tokens {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at: self.expires_at,
            scope: self.scope.clone(),
        }
    }
}

/// Token store backed by `<data>/credentials.json`, written atomically.
pub struct FileCredentials {
    path: PathBuf,
    lock: Mutex<()>,
    /// When set, token refreshes are only saved while the file still belongs to this account, so
    /// a worker of a replaced sign-in cannot overwrite the new one.
    expect_user: Option<String>,
}

pub(crate) fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

fn open_parent(dir: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(dir)
}

fn open_relative(parent: &File, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // SAFETY: `parent` stays open and `name` is a valid C string. A successful call returns a fresh fd.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_int) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is owned by this call and has not been handed off yet.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stage_private(parent: &File) -> Result<(CString, File)> {
    let stage = CString::new(format!(".credentials-{}.tmp", random_hex(16)?)).expect("hex filename has no NUL");
    let file = open_relative(parent, &stage, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW, 0o600)?;
    Ok((stage, file))
}

fn sync_directory(parent: &File) -> io::Result<()> {
    let result = parent.sync_all();
    #[cfg(target_os = "linux")]
    if result.as_ref().is_err_and(|e| matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP))) {
        // Some Kobo vfat mounts reject directory fsync. Flush that filesystem instead; do not
        // suppress the failure on other filesystems or treat a failed fallback as success.
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        let fd = parent.as_raw_fd();
        // SAFETY: `fd` stays open and `stat` has space for the result.
        if unsafe { libc::fstatfs(fd, stat.as_mut_ptr()) } == 0
            // SAFETY: successful fstatfs initialized the result.
            && i128::from(unsafe { stat.assume_init() }.f_type) == i128::from(libc::MSDOS_SUPER_MAGIC)
        {
            // SAFETY: `fd` is still open and identifies the filesystem to flush.
            return if unsafe { libc::syncfs(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
        }
    }
    result
}

fn write_private(parent: &File, content: &[u8], sync: impl FnOnce(&File) -> io::Result<()>) -> Result<()> {
    let (stage, mut file) = stage_private(parent)?;
    let fd = parent.as_raw_fd();
    let published = (|| {
        file.write_all(content)?;
        file.sync_all()?;
        // SAFETY: `fd` stays open and both names are NUL-terminated single path components.
        if unsafe { libc::renameat(fd, stage.as_ptr(), fd, CREDENTIALS.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(e) = published {
        // SAFETY: `fd` stays open and the NUL-terminated staging name is valid.
        unsafe { libc::unlinkat(fd, stage.as_ptr(), 0) };
        return Err(e.into());
    }
    sync(parent)
        .map_err(|e| Error::UnknownOutcome(format!("credentials were replaced, but the replacement may not survive a restart: {e}")))
}

fn decode_credentials(bytes: &[u8]) -> Result<Credentials> {
    serde_json::from_slice(bytes).map_err(|_| Error::Data("credentials file is damaged".into()))
}

fn rotation_io(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::NotFound {
        Error::NeedsAuthorization
    } else {
        e.into()
    }
}

impl FileCredentials {
    pub fn new(data_dir: &Path) -> FileCredentials {
        FileCredentials { path: data_dir.join(OsStr::from_bytes(CREDENTIALS.to_bytes())), lock: Mutex::new(()), expect_user: None }
    }

    fn parent(&self) -> &Path {
        self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
    }

    /// A store whose token loads and saves reject credentials belonging to another account.
    pub fn for_account(data_dir: &Path, user_id: &str) -> FileCredentials {
        let mut f = FileCredentials::new(data_dir);
        f.expect_user = Some(user_id.to_string()).filter(|u| !u.is_empty());
        f
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn load_credentials(&self) -> Result<Option<Credentials>> {
        match std::fs::read(&self.path) {
            Ok(b) => decode_credentials(&b).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Atomically replaces the credentials and flushes the replacement to storage.
    ///
    /// `Err(Error::UnknownOutcome(_))` means the replacement is already visible in the opened
    /// directory, but the durability flush failed; the old credentials were not restored. Other
    /// errors leave the credentials unchanged. This flush covers the credential entry in its
    /// immediate directory, not any ancestor directory entries created by this call.
    pub fn save_credentials(&self, c: &Credentials) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        let bytes = serde_json::to_vec(c)?;
        fs::create_dir_all(self.parent())?;
        write_private(&open_parent(self.parent())?, &bytes, sync_directory)
    }

    pub fn clear(&self) -> Result<()> {
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }
}

impl TokenStore for FileCredentials {
    fn load(&self) -> Result<Option<Tokens>> {
        match self.load_credentials()? {
            Some(c) if self.expect_user.as_deref().is_some_and(|u| c.user_id != u) => Err(Error::NeedsAuthorization),
            Some(c) => Ok(Some(c.tokens())),
            None => Ok(None),
        }
    }

    /// Replaces only the token fields; the app credentials are kept. The same commit and
    /// durability semantics as [`FileCredentials::save_credentials`] apply.
    fn save(&self, t: &Tokens) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        // Read the account binding and write the update through the same pinned directory.
        let parent = open_parent(self.parent()).map_err(rotation_io)?;
        let mut bytes = Vec::new();
        open_relative(&parent, CREDENTIALS, libc::O_RDONLY, 0).map_err(rotation_io)?.read_to_end(&mut bytes)?;
        let mut c = decode_credentials(&bytes)?;
        if self.expect_user.as_deref().is_some_and(|u| c.user_id != u) {
            return Err(Error::NeedsAuthorization);
        }
        c.access_token = t.access_token.clone();
        c.refresh_token = t.refresh_token.clone();
        c.expires_at = t.expires_at;
        c.scope = t.scope.clone();
        write_private(&parent, &serde_json::to_vec(&c)?, sync_directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_file_is_private_at_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (name, file) = stage_private(&open_parent(dir.path()).unwrap()).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let path = dir.path().join(OsStr::from_bytes(name.to_bytes()));
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn publication_stays_in_the_opened_directory_when_an_ancestor_is_retargeted() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        let other = root.path().join("other");
        let ancestor = root.path().join("selected");
        fs::create_dir_all(original.join("data")).unwrap();
        fs::create_dir_all(other.join("data")).unwrap();
        symlink(&original, &ancestor).unwrap();
        let parent = open_parent(&ancestor.join("data")).unwrap();
        fs::remove_file(&ancestor).unwrap();
        symlink(&other, &ancestor).unwrap();
        write_private(&parent, b"replacement", sync_directory).unwrap();
        assert_eq!(fs::read(original.join("data/credentials.json")).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(original.join("data")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(other.join("data")).unwrap().count(), 0);
    }

    #[test]
    fn failed_directory_flush_reports_the_already_visible_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        fs::write(&path, b"original").unwrap();
        let error = write_private(&open_parent(dir.path()).unwrap(), b"replacement", |_| {
            assert_eq!(fs::read(&path).unwrap(), b"replacement");
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert!(matches!(error, Error::UnknownOutcome(message) if message.contains("credentials were replaced")));
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn token_load_respects_bound_account_and_allows_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let unbound = FileCredentials::new(dir.path());
        let bound = FileCredentials::for_account(dir.path(), "A");
        assert!(bound.load().unwrap().is_none());
        let cfg = AppConfig::new("client", "secret", "http://localhost/cb");
        let tokens = Tokens { access_token: "b-access".into(), refresh_token: "b-refresh".into(), expires_at: 123, scope: String::new() };
        assert!(matches!(bound.save(&tokens), Err(Error::NeedsAuthorization)));
        let mut credentials = Credentials::new(&cfg, &tokens);
        credentials.user_id = "B".into();
        unbound.save_credentials(&credentials).unwrap();
        assert!(matches!(bound.load(), Err(Error::NeedsAuthorization)));
        let rotated = Tokens { access_token: "rotated-access".into(), refresh_token: "rotated-refresh".into(), ..tokens };
        assert!(matches!(bound.save(&rotated), Err(Error::NeedsAuthorization)));
        assert_eq!(unbound.load_credentials().unwrap().unwrap(), credentials);
        credentials.user_id = "A".into();
        unbound.save_credentials(&credentials).unwrap();
        bound.save(&rotated).unwrap();
        assert_eq!(bound.load().unwrap().unwrap(), rotated);
        let saved = unbound.load_credentials().unwrap().unwrap();
        assert_eq!(saved.user_id, credentials.user_id);
        assert_eq!(saved.client_secret, credentials.client_secret);
    }
}
