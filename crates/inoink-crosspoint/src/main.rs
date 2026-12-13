//! Host companion for the CrossPoint SD plugin. The reader never receives Inoreader credentials.

mod catalog;
#[cfg(test)]
mod edition;
mod epub;
mod http;
mod pairing;
mod setup;
mod worker;

#[cfg(test)]
mod tests;

use inoink::credentials::{Credentials, FileCredentials};
use inoink::util::{random_hex, sha256_hex};
use inoink::{Error, Result};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const HELP: &str = "InoInk for CrossPoint\n\n  inoink-crosspoint setup --data DIR\n  inoink-crosspoint serve --data DIR [--listen IP:PORT]\n  inoink-crosspoint pair --data DIR --origin URL --out DIR\n  inoink-crosspoint revoke --data DIR --device ID\n\nServe a read-only article catalog on a trusted network. See doc/INOINK-CROSSPOINT.md.";

fn invalid(message: &str) -> Error {
    Error::InvalidRequest(message.into())
}

fn flags<'a>(args: &'a [String], allowed: &[&str]) -> Result<BTreeMap<&'a str, &'a str>> {
    let mut flags = BTreeMap::new();
    for chunk in args.chunks(2) {
        let name = chunk[0].as_str();
        let flag_error = || invalid("Unknown, duplicate, or missing option. See --help.");
        let value = chunk
            .get(1)
            .filter(|v| !v.is_empty() && !v.starts_with("--"))
            .ok_or_else(flag_error)?;
        if !allowed.contains(&name) || flags.insert(name, value.as_str()).is_some() {
            return Err(flag_error());
        }
    }
    Ok(flags)
}

fn required<'a>(flags: &BTreeMap<&str, &'a str>, name: &str) -> Result<&'a str> {
    flags
        .get(name)
        .copied()
        .ok_or_else(|| invalid(&format!("{name} is required.")))
}

fn listen_addr(value: &str) -> Result<SocketAddr> {
    let addr = value
        .parse::<SocketAddr>()
        .map_err(|_| invalid("Use a loopback or private IPv4 listen address and port."))?;
    if !matches!(addr.ip(), IpAddr::V4(ip) if ip.is_private() || ip.is_loopback())
        || addr.port() == 0
    {
        return Err(invalid(
            "Use a loopback or private IPv4 listen address and port.",
        ));
    }
    Ok(addr)
}

fn private(meta: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == mode
}

fn absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn verify_data(data: &Path) -> Result<()> {
    if !fs::symlink_metadata(data).is_ok_and(|m| m.is_dir() && private(&m, 0o700)) {
        return Err(invalid(
            "Use a dedicated companion data directory you own with permissions 0700.",
        ));
    }
    if inoink::snapshot::is_sandbox(data) || !absent(&data.join("inoink.db")) {
        return Err(invalid(
            "Do not use Kobo or preview data for the CrossPoint companion.",
        ));
    }
    Ok(())
}

/// Pin the process to the opened directory before taking its lock and before starting any
/// workers. Setup/serve and their path-based libraries then use only paths relative to this
/// directory, not the caller's potentially retargetable path. Only command entry points may
/// change the process cwd; it is deliberately never restored while a command is alive.
fn enter_data(path: &Path) -> Result<&'static Path> {
    let directory_error =
        || invalid("Use a dedicated companion data directory you own with permissions 0700.");
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| directory_error())?;
    if !private(&directory.metadata()?, 0o700) {
        return Err(directory_error());
    }
    // SAFETY: directory is a live fd opened with O_DIRECTORY. The command owns the cwd.
    if unsafe { libc::fchdir(directory.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let data = Path::new(".");
    verify_data(data)?;
    Ok(data)
}

fn lock_data(data: &Path) -> Result<File> {
    verify_data(data)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(data.join("serve.lock"))?;
    let meta = lock.metadata()?;
    if !meta.is_file() || !private(&meta, 0o600) || meta.nlink() != 1 {
        return Err(invalid(
            "The companion lock must be a private regular file.",
        ));
    }
    lock.try_lock().map_err(|_| {
        invalid("Another companion is already serving or setting up this data directory.")
    })?;
    Ok(lock)
}

fn load_companion_credentials(data: &Path) -> Result<Option<Credentials>> {
    match fs::symlink_metadata(data.join("credentials.json")) {
        Ok(m) if m.is_file() && private(&m, 0o600) && m.nlink() == 1 => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {
            return Err(invalid(
                "Companion credentials.json must be a private regular file (0600).",
            ))
        }
    }
    let credentials = FileCredentials::new(data)
        .load_credentials()
        .map_err(|_| invalid("Could not read companion credentials."))?
        .ok_or_else(|| invalid("Companion credentials disappeared."))?;
    if credentials.user_id.trim().is_empty() {
        return Err(invalid(
            "Companion credentials are not bound to an Inoreader account.",
        ));
    }
    Ok(Some(credentials))
}

fn binding_error() -> Error {
    invalid(
        "This companion data directory belongs to a different account or has an invalid binding.",
    )
}

fn read_binding(data: &Path) -> Result<Option<String>> {
    let path = data.join("account.sha256");
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() && private(&m, 0o600) && m.len() == 64 => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if [
                "crosspoint.db",
                "crosspoint.db-wal",
                "crosspoint.db-shm",
                "cache",
                "devices",
            ]
            .iter()
            .any(|name| !absent(&data.join(name)))
            {
                return Err(binding_error());
            }
            return Ok(None);
        }
        _ => return Err(binding_error()),
    }
    let digest = fs::read_to_string(path).map_err(|_| binding_error())?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(binding_error());
    }
    Ok(Some(digest))
}

fn check_binding(binding: Option<&str>, expected: &str) -> Result<()> {
    if binding.is_some_and(|actual| actual != expected) {
        return Err(binding_error());
    }
    Ok(())
}

// Caller holds the directory lock. A durable, no-replace marker is published before any new
// credentials. A crash between the two steps leaves a directory reserved for the same account.
fn bind_account(data: &Path, expected: &str) -> Result<()> {
    bind_account_with_sync(data, expected, |data| File::open(data)?.sync_all())
}

fn bind_account_with_sync(
    data: &Path,
    expected: &str,
    sync: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    if let Some(binding) = read_binding(data)? {
        check_binding(Some(&binding), expected)?;
    } else {
        let stage = data.join(format!(".account-{}", random_hex(16)?));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage)?;
        let linked = (|| {
            file.write_all(expected.as_bytes())?;
            file.sync_all()?;
            fs::hard_link(&stage, data.join("account.sha256"))
        })();
        let _ = fs::remove_file(stage);
        linked?;
    }
    // Also flush when the previous publication stopped after linking the marker but before sync.
    Ok(sync(data)?)
}

fn setup_binding(data: &Path) -> Result<Option<String>> {
    let binding = read_binding(data)?;
    let Some(credentials) = load_companion_credentials(data)? else {
        return Ok(binding);
    };
    let digest = sha256_hex(credentials.user_id.as_bytes());
    check_binding(binding.as_deref(), &digest)?;
    Ok(Some(digest))
}

fn save_setup_credentials(
    data: &Path,
    prior: Option<&str>,
    credentials: &Credentials,
) -> Result<()> {
    inoink::snapshot::require_read_scope(&credentials.tokens())?;
    if credentials.user_id.trim().is_empty() {
        return Err(binding_error());
    }
    let expected = sha256_hex(credentials.user_id.as_bytes());
    check_binding(prior, &expected)?;
    verify_data(data)?;
    let current = setup_binding(data)?;
    if current.as_deref() != prior
        && !(prior.is_none()
            && current.as_deref() == Some(expected.as_str())
            && absent(&data.join("credentials.json")))
    {
        // An initial attempt may have reserved this directory for the same account. It must
        // never replace credentials it did not know about, or take over a different reservation.
        return Err(binding_error());
    }
    bind_account(data, &expected)?;
    FileCredentials::new(data).save_credentials(credentials)
}

fn read_account(data: &Path) -> Result<(String, String)> {
    let credentials = load_companion_credentials(data)?
        .ok_or_else(|| invalid("Missing companion credentials. Run setup first."))?;
    inoink::snapshot::require_read_scope(&credentials.tokens())?;
    let digest = sha256_hex(credentials.user_id.as_bytes());
    Ok((credentials.user_id, digest))
}

fn account(data: &Path) -> Result<String> {
    let (id, digest) = read_account(data)?;
    bind_account(data, &digest)?;
    Ok(id)
}

fn pair_account(data: &Path) -> Result<String> {
    verify_data(data)?;
    // Existing bound directories may still pair while serving. First binding, including the
    // legacy CLI authorization fallback, must serialize with setup and serve.
    if let Some(binding) = read_binding(data)? {
        let (id, digest) = read_account(data)?;
        check_binding(Some(&binding), &digest)?;
        return Ok(id);
    }
    let _lock = lock_data(data)?;
    account(data)
}

fn serve(path: &Path, listen: SocketAddr) -> Result<()> {
    let data = enter_data(path)?;
    let _lock = lock_data(data)?;
    let account = account(data)?;
    let store = inoink::store::Store::open(&data.join("crosspoint.db"), &account)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let worker = worker::Worker::start(data, &account)?;
    let state = http::AppState::new(
        worker::cache(data, &account),
        store,
        data.to_owned(),
        account,
        worker.ready(),
    );
    let result = runtime.block_on(http::serve(listen, state));
    result.and(worker.shutdown())
}

fn run(args: &[String]) -> Result<()> {
    let Some((command, rest)) = args.split_first() else {
        println!("{HELP}");
        return Ok(());
    };
    match command.as_str() {
        "--help" | "-h" if rest.is_empty() => println!("{HELP}"),
        "setup" => {
            let flags = flags(rest, &["--data"])?;
            let data: PathBuf = Path::new(required(&flags, "--data")?)
                .components()
                .collect();
            setup::run(&data)?;
        }
        "serve" => {
            let flags = flags(rest, &["--data", "--listen"])?;
            let data: PathBuf = Path::new(required(&flags, "--data")?)
                .components()
                .collect();
            serve(
                &data,
                listen_addr(flags.get("--listen").copied().unwrap_or("127.0.0.1:8787"))?,
            )?;
        }
        "pair" => {
            let flags = flags(rest, &["--data", "--origin", "--out"])?;
            let data: PathBuf = Path::new(required(&flags, "--data")?)
                .components()
                .collect();
            let origin = pairing::parse_origin(required(&flags, "--origin")?)?;
            // Resolve relative bundle destinations against the caller's cwd, not the data dir.
            let out = std::path::absolute(required(&flags, "--out")?)?;
            let data = enter_data(&data)?;
            let account = pair_account(data)?;
            let id = pairing::pair(data, &account, &origin, &out)?;
            println!("Paired reader {id}. If InoInk is already installed, copy only the generated config.json into that installation. Otherwise copy the generated inoink folder to /plugins/ on the reader's SD card.");
        }
        "revoke" => {
            let flags = flags(rest, &["--data", "--device"])?;
            let data: PathBuf = Path::new(required(&flags, "--data")?)
                .components()
                .collect();
            let device = required(&flags, "--device")?;
            let data = enter_data(&data)?;
            pairing::revoke(data, device)?;
            println!("Pairing revoked.");
        }
        _ => return Err(invalid("Unknown command. See --help.")),
    }
    Ok(())
}

fn command_error_message<'a>(command: Option<&str>, error: &'a Error) -> &'a str {
    match (command, error) {
        (_, Error::InvalidRequest(message)) => message,
        (_, Error::PermissionDenied(_)) => "CrossPoint requires a separate read-only authorization.",
        (Some("revoke"), Error::UnknownOutcome(_)) => {
            "Pairing revoked, but the revocation may not survive a restart. Rerun the same revoke command to flush the removal."
        }
        _ => "The CrossPoint companion could not complete the operation.",
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                command_error_message(args.first().map(String::as_str), &error)
            );
            std::process::ExitCode::FAILURE
        }
    }
}
