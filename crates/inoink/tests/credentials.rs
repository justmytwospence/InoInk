use inoink::api::{AppConfig, TokenStore, Tokens};
use inoink::credentials::{Credentials, FileCredentials};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;

const CHILD_DIR: &str = "INOINK_TEST_CREDENTIAL_CHILD_DIR";

#[test]
fn credentials_publication_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let store = FileCredentials::new(&dir);
    let path = dir.join("credentials.json");
    let config = AppConfig::new("app-id", "test-app-key", "http://localhost/callback");
    let tokens = Tokens { access_token: "access".into(), refresh_token: "refresh".into(), expires_at: 42, scope: "read".into() };
    store.save_credentials(&Credentials::new(&config, &tokens)).unwrap();
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    store.save(&Tokens { access_token: "rotated".into(), ..tokens }).unwrap();
    assert_eq!(store.load().unwrap().unwrap().access_token, "rotated");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn publishes_and_rotates_private_credentials_with_umask_022() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("untouched");
    fs::write(&target, "sentinel").unwrap();
    // Publishing replaces a destination symlink itself, not the file to which it points.
    symlink(&target, dir.path().join("credentials.json")).unwrap();
    // A deterministic staging path allowed following this link before publishing credentials.
    let legacy_stage = dir.path().join("credentials.json.part");
    symlink(&target, &legacy_stage).unwrap();
    let child = Command::new("/bin/sh")
        .args(["-c", "umask 022; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "credentials_publication_child"])
        .env(CHILD_DIR, dir.path())
        .output()
        .unwrap();
    assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
    assert_eq!(fs::read_to_string(target).unwrap(), "sentinel");
    assert!(fs::symlink_metadata(legacy_stage).unwrap().is_symlink());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn failed_rename_leaves_the_destination_and_removes_the_stage() {
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("credentials.json");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), "original").unwrap();
    let config = AppConfig::new("app-id", "test-app-key", "http://localhost/callback");
    let tokens = Tokens { access_token: "access".into(), refresh_token: "refresh".into(), expires_at: 42, scope: "read".into() };
    let error = FileCredentials::new(dir.path()).save_credentials(&Credentials::new(&config, &tokens)).unwrap_err();
    assert!(matches!(error, inoink::Error::Io(_)));
    assert_eq!(fs::read_to_string(destination.join("sentinel")).unwrap(), "original");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
