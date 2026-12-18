//! Reader-specific, revocable credentials. Pairings in this slice are always read-only.

use inoink::error::Error;
use inoink::util::{random_hex, sha256_hex};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;
use url::{Host, Url};

const STATIC_FILES: &[(&str, &[u8])] = &[
    (
        "device.json",
        include_bytes!("../../../contrib/crosspoint/inoink/device.json"),
    ),
    (
        "manifest.json",
        include_bytes!("../../../contrib/crosspoint/inoink/manifest.json"),
    ),
    (
        "plugin.js",
        include_bytes!("../../../contrib/crosspoint/inoink/plugin.js"),
    ),
    (
        "README.md",
        include_bytes!("../../../contrib/crosspoint/inoink/README.md"),
    ),
    ("LICENSE", include_bytes!("../../../LICENSE-AGPLv3")),
];

#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    account: String,
    token_sha256: String,
    // Reserved for a future hardware-verified completion feature. Reject write permissions now.
    mark_read: bool,
}

fn invalid() -> Error {
    Error::InvalidRequest("invalid pairing request".into())
}

fn storage() -> Error {
    Error::Io("pairing storage operation failed".into())
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse the CLI's raw value before URL normalization can hide userinfo or a path prefix.
pub fn parse_origin(input: &str) -> inoink::Result<Url> {
    if input
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(invalid());
    }
    let (_, rest) = input.split_once("://").ok_or_else(invalid)?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.contains('@') || !matches!(&rest[authority_end..], "" | "/") {
        return Err(invalid());
    }
    let url = Url::parse(input).map_err(|_| invalid())?;
    validate_origin(&url)?;
    if url.scheme() == "http" {
        let host = authority.split(':').next().ok_or_else(invalid)?;
        if !matches!(url.host(), Some(Host::Ipv4(ip)) if host == ip.to_string()) {
            return Err(invalid());
        }
    }
    Ok(url)
}

/// Validate a parsed origin; callers receiving text must use `parse_origin` first because URL
/// parsing discards empty userinfo and normalizes dot segments and numeric hosts.
pub fn validate_origin(origin: &Url) -> inoink::Result<()> {
    if !matches!(origin.scheme(), "http" | "https")
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
        || origin.host().is_none()
    {
        return Err(invalid());
    }
    if origin.scheme() == "http" {
        match origin.host() {
            Some(Host::Ipv4(ip)) if ip.is_loopback() || ip.is_private() => (),
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

fn private_dir(path: &Path) -> inoink::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(storage()),
    }
    let meta = fs::symlink_metadata(path).map_err(|_| storage())?;
    if !meta.is_dir() || meta.mode() & 0o777 != 0o700 {
        return Err(storage());
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> inoink::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| storage())?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|_| storage())
}

// Unlike rename(), these operations do not replace even an empty destination directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish(source: &Path, dest: &Path) -> inoink::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source = CString::new(source.as_os_str().as_bytes()).map_err(|_| storage())?;
    let dest = CString::new(dest.as_os_str().as_bytes()).map_err(|_| storage())?;
    #[cfg(target_os = "linux")]
    // SAFETY: both strings are NUL-terminated and live through the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: both strings are NUL-terminated and live through the call.
    let result = unsafe { libc::renamex_np(source.as_ptr(), dest.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(storage())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn publish(_source: &Path, _dest: &Path) -> inoink::Result<()> {
    Err(Error::Unsupported(
        "atomic pairing publication is unavailable on this platform".into(),
    ))
}

struct Cleanup<'a> {
    stage: PathBuf,
    record: Option<PathBuf>,
    temporary_record: Option<PathBuf>,
    devices_dir: &'a File,
}
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.stage);
        if let Some(path) = &self.record {
            let _ = fs::remove_file(path);
        }
        if let Some(path) = &self.temporary_record {
            let _ = fs::remove_file(path);
        }
        if self.record.is_some() || self.temporary_record.is_some() {
            // Best-effort rollback: the operation is already returning an error and has not
            // published a bundle containing this record's token.
            let _ = self.devices_dir.sync_all();
        }
    }
}

/// Flushes the pairing record before publishing the reader bundle. This does not flush the
/// bundle's output filesystem after publication.
pub fn pair(data: &Path, account: &str, origin: &Url, out: &Path) -> inoink::Result<String> {
    pair_with_sync(data, account, origin, out, File::sync_all)
}

fn pair_with_sync(
    data: &Path,
    account: &str,
    origin: &Url,
    out: &Path,
    sync_devices: impl FnOnce(&File) -> io::Result<()>,
) -> inoink::Result<String> {
    validate_origin(origin)?;
    if account.is_empty() {
        return Err(Error::NeedsAuthorization);
    }
    let devices = data.join("devices");
    private_dir(&devices)?;
    let devices_dir = File::open(&devices).map_err(|_| storage())?;
    // Persist the directory's own entry too, including on retry after a failed first sync.
    File::open(data)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| storage())?;
    let id = random_hex(8)?;
    let token = format!("{id}.{}", random_hex(32)?);
    let stage = out.join(format!(".inoink-{}", random_hex(16)?));
    DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|_| storage())?;
    let mut cleanup = Cleanup {
        stage: stage.clone(),
        record: None,
        temporary_record: None,
        devices_dir: &devices_dir,
    };
    for (name, bytes) in STATIC_FILES {
        write_private(&stage.join(name), bytes)?;
    }
    let config =
        serde_json::json!({"origin": origin.origin().ascii_serialization(), "token": token});
    write_private(&stage.join("config.json"), &serde_json::to_vec(&config)?)?;
    let record = Record {
        account: sha256_hex(account.as_bytes()),
        token_sha256: sha256_hex(token.as_bytes()),
        mark_read: false,
    };
    // Stage the record on the data filesystem, then link it exclusively into place.
    let temporary_record = devices.join(format!(".{}", random_hex(16)?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary_record)
        .map_err(|_| storage())?;
    cleanup.temporary_record = Some(temporary_record.clone());
    file.write_all(&serde_json::to_vec(&record)?)
        .and_then(|()| file.sync_all())
        .map_err(|_| storage())?;
    drop(file);
    let record_path = devices.join(format!("{id}.json"));
    let linked = fs::hard_link(&temporary_record, &record_path);
    let removed = fs::remove_file(&temporary_record);
    if linked.is_err() {
        return Err(storage());
    }
    cleanup.record = Some(record_path);
    removed.map_err(|_| storage())?;
    cleanup.temporary_record = None;
    sync_devices(&devices_dir).map_err(|_| {
        Error::Io("pairing record could not be flushed; reader bundle was not published".into())
    })?;
    publish(&stage, &out.join("inoink"))?;
    cleanup.record = None;
    Ok(id)
}

pub fn authenticate(data: &Path, account: &str, bearer: &str) -> inoink::Result<Device> {
    let denied = || Error::NeedsAuthorization;
    let (id, secret) = bearer.split_once('.').ok_or_else(denied)?;
    if !hex(id, 16) || !hex(secret, 64) || account.is_empty() {
        return Err(denied());
    }
    let bytes = fs::read(data.join("devices").join(format!("{id}.json"))).map_err(|_| denied())?;
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| denied())?;
    let digest = sha256_hex(bearer.as_bytes());
    let binding = sha256_hex(account.as_bytes());
    if !hex(&record.token_sha256, 64)
        || !hex(&record.account, 64)
        || record.mark_read
        || !bool::from(record.token_sha256.as_bytes().ct_eq(digest.as_bytes()))
        || !bool::from(record.account.as_bytes().ct_eq(binding.as_bytes()))
    {
        return Err(denied());
    }
    Ok(Device { id: id.to_owned() })
}

/// Removes the record and flushes the devices directory, even if the record was already absent.
/// `Error::UnknownOutcome` means the record is absent, but its removal may not survive a restart.
pub fn revoke(data: &Path, id: &str) -> inoink::Result<()> {
    revoke_with_sync(data, id, File::sync_all)
}

fn revoke_with_sync(
    data: &Path,
    id: &str,
    sync_devices: impl FnOnce(&File) -> io::Result<()>,
) -> inoink::Result<()> {
    if !hex(id, 16) {
        return Err(invalid());
    }
    let devices = data.join("devices");
    let devices_dir = File::open(&devices).map_err(|_| storage())?;
    match fs::remove_file(devices.join(format!("{id}.json"))) {
        Ok(()) => (),
        // A previous attempt may have unlinked the record without flushing the directory.
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(_) => return Err(storage()),
    }
    sync_devices(&devices_dir).map_err(|_| {
        Error::UnknownOutcome(
            "pairing was revoked, but the revocation may not survive a restart".into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use inoink::credentials::{Credentials, FileCredentials};
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, tempfile::TempDir) {
        let data = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let credentials = Credentials {
            client_id: "client".into(),
            client_secret: "inoreader-secret".into(),
            redirect_uri: "https://example.com/callback".into(),
            access_token: "access-secret".into(),
            refresh_token: "refresh-secret".into(),
            expires_at: 0,
            scope: "read".into(),
            user_id: "account-a".into(),
            user_name: "name".into(),
        };
        FileCredentials::new(data.path())
            .save_credentials(&credentials)
            .unwrap();
        (data, out)
    }

    #[test]
    fn pair_authenticate_revoke_and_do_not_leak_credentials() {
        let (data, out) = setup();
        let id = pair(
            data.path(),
            "account-a",
            &parse_origin("http://192.168.1.5:8787/").unwrap(),
            out.path(),
        )
        .unwrap();
        let dir = out.path().join("inoink");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let config = fs::read_to_string(dir.join("config.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&config).unwrap();
        let token = json["token"].as_str().unwrap();
        assert_eq!(json["origin"], "http://192.168.1.5:8787");
        assert_eq!(
            authenticate(data.path(), "account-a", token).unwrap().id,
            id
        );
        assert!(authenticate(data.path(), "account-b", token).is_err());
        assert!(authenticate(
            data.path(),
            "account-a",
            &format!("{id}.{}", "0".repeat(64))
        )
        .is_err());
        assert!(authenticate(data.path(), "account-a", "../../credentials.json.x").is_err());
        let record =
            fs::read_to_string(data.path().join("devices").join(format!("{id}.json"))).unwrap();
        assert!(!record.contains(token));
        let names: std::collections::BTreeSet<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "LICENSE",
                "README.md",
                "config.json",
                "device.json",
                "manifest.json",
                "plugin.js"
            ]
            .map(str::to_owned)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        );
        for name in names {
            let path = dir.join(name);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let content = fs::read_to_string(path).unwrap();
            for secret in [
                "inoreader-secret",
                "refresh-secret",
                "access-secret",
                "https://example.com/callback",
            ] {
                assert!(!content.contains(secret));
            }
        }
        assert_eq!(
            fs::read(dir.join("LICENSE")).unwrap(),
            include_bytes!("../../../LICENSE-AGPLv3")
        );
        let manifest: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../contrib/crosspoint/inoink/device.json"
        ))
        .unwrap();
        assert!(manifest.get("events").is_none());
        assert!(revoke(data.path(), "../credentials").is_err());
        revoke(data.path(), &id).unwrap();
        assert!(authenticate(data.path(), "account-a", token).is_err());
    }

    #[test]
    fn failed_duplicate_does_not_replace_or_leave_record() {
        let (data, out) = setup();
        let origin = parse_origin("https://example.com").unwrap();
        let id = pair(data.path(), "account-a", &origin, out.path()).unwrap();
        let original = fs::read(out.path().join("inoink/config.json")).unwrap();
        assert!(pair(data.path(), "account-a", &origin, out.path()).is_err());
        assert_eq!(
            fs::read(out.path().join("inoink/config.json")).unwrap(),
            original
        );
        let records: Vec<_> = fs::read_dir(data.path().join("devices"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            records,
            vec![std::ffi::OsString::from(format!("{id}.json"))]
        );
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_pairing_record_flush_prevents_bundle_publication() {
        let (data, out) = setup();
        let devices = data.path().join("devices");
        let origin = parse_origin("https://example.com").unwrap();
        let error = pair_with_sync(data.path(), "account-a", &origin, out.path(), |_| {
            let entries: Vec<_> = fs::read_dir(&devices)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].extension().unwrap(), "json");
            assert!(!out.path().join("inoink").exists());
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert!(
            matches!(error, Error::Io(message) if message.contains("reader bundle was not published"))
        );
        assert_eq!(fs::read_dir(devices).unwrap().count(), 0);
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn failed_revocation_flush_reports_uncertainty_after_removal() {
        let (data, out) = setup();
        let origin = parse_origin("https://example.com").unwrap();
        let id = pair(data.path(), "account-a", &origin, out.path()).unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(out.path().join("inoink/config.json")).unwrap())
                .unwrap();
        let token = config["token"].as_str().unwrap();
        assert!(authenticate(data.path(), "account-a", token).is_ok());
        let error = revoke_with_sync(data.path(), &id, |_| {
            assert!(authenticate(data.path(), "account-a", token).is_err());
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert!(
            matches!(error, Error::UnknownOutcome(message) if message.contains("pairing was revoked"))
        );
        assert_eq!(
            fs::read_dir(data.path().join("devices")).unwrap().count(),
            0
        );
        let mut flushed = false;
        revoke_with_sync(data.path(), &id, |devices_dir| {
            assert!(authenticate(data.path(), "account-a", token).is_err());
            flushed = true;
            devices_dir.sync_all()
        })
        .unwrap();
        assert!(flushed, "retry must flush even when the record is absent");
        assert!(authenticate(data.path(), "account-a", token).is_err());
    }

    #[test]
    fn revoke_does_not_ignore_other_unlink_errors() {
        let (data, _out) = setup();
        let id = "0123456789abcdef";
        let record = data.path().join("devices").join(format!("{id}.json"));
        fs::create_dir_all(&record).unwrap();
        assert!(revoke_with_sync(data.path(), id, |_| panic!("unexpected flush")).is_err());
        assert!(record.is_dir());
    }

    #[test]
    fn origin_is_bare_and_http_is_numeric_private_or_loopback() {
        for good in [
            "http://127.0.0.1:8787",
            "http://10.2.3.4/",
            "https://example.com:443",
        ] {
            assert!(parse_origin(good).is_ok(), "{good}");
        }
        for bad in [
            "http://localhost",
            "http://8.8.8.8",
            "http://[::1]",
            "ftp://10.0.0.1",
            "https://@example.com",
            "https://user@example.com",
            "https://example.com/a/..",
            "https://example.com/?",
            "https://example.com/#",
            "http://127.1",
            "http://0177.0.0.1",
            "http://2130706433",
        ] {
            assert!(parse_origin(bad).is_err(), "{bad}");
        }
    }
}
