//! One read-only, periodically refreshed account, shared with the local HTTP service.

use inoink::api::{
    ApiClient, AppConfig, Body, HttpRequest, HttpResponse, Method, SystemClock, TokenStore,
    Transport, UreqTransport,
};
use inoink::cache::{Cache, CacheConfig};
use inoink::content::images::UreqFetcher;
use inoink::content::PreparationLimits;
use inoink::credentials::FileCredentials;
use inoink::snapshot::{ReadOnlyTokens, ReadOnlyTransport};
use inoink::store::Store;
use inoink::sync::{Reason, SyncConfig, SyncEngine, SyncError};
use inoink::{Error, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(15 * 60);

pub(crate) const PREPARATION_LIMITS: PreparationLimits = PreparationLimits {
    max_input_bytes: 16 * 1024 * 1024,
    max_output_bytes: 16 * 1024 * 1024,
    max_url_bytes: 8192,
    max_url_work: 16 * 1024 * 1024,
    external_links: true,
};

pub fn cache(data: &Path, account: &str) -> Cache {
    Cache::new(
        &data.join("cache"),
        account,
        CacheConfig {
            extract_stubs: true,
            preparation_limits: Some(PREPARATION_LIMITS),
            ..Default::default()
        },
    )
    .with_diagnostics(false)
}

fn denied() -> Error {
    Error::PermissionDenied("Request is not permitted by the read-only policy.".into())
}

// Reuse the snapshot's strict URL, origin and endpoint checks. The full sync additionally
// lists IDs (up to 1000 per page), which the deliberately bounded snapshot does not need.
struct ReadTransport {
    snapshot: ReadOnlyTransport,
    inner: Arc<dyn Transport>,
    ids_url: String,
    failed: Arc<AtomicBool>,
}

impl ReadTransport {
    fn new(inner: Arc<dyn Transport>, cfg: &AppConfig, failed: Arc<AtomicBool>) -> Result<Self> {
        let snapshot = ReadOnlyTransport::new(inner.clone(), cfg)?;
        Ok(Self {
            snapshot,
            inner,
            ids_url: format!("{}/stream/items/ids?", cfg.base_url.trim_end_matches('/')),
            failed,
        })
    }
}

impl Transport for ReadTransport {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse> {
        // Only refresh is needed by a running worker, never an authorization-code exchange.
        if req.method == Method::Post
            && !matches!(&req.body, Some(Body::Form(form)) if {
                let mut grants = form.iter().filter(|(key, _)| key == "grant_type");
                matches!(grants.next(), Some((_, value)) if value == "refresh_token") && grants.next().is_none()
            })
        {
            return Err(denied());
        }
        let result = if req.method == Method::Get
            && req.body.is_none()
            && req.url.starts_with(&self.ids_url)
            && !req.url.contains('#')
            && !req
                .url
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
        {
            self.inner.send(req)
        } else {
            self.snapshot.send(req)
        };
        if result
            .as_ref()
            .map_or(true, |r| !(200..300).contains(&r.status))
        {
            self.failed.store(true, Ordering::Relaxed);
        }
        result
    }
}

fn record_success(store: &mut Store, ready: &AtomicBool, success: bool) -> Result<()> {
    if success {
        store.set_meta("crosspoint_synced", "1")?;
        ready.store(true, Ordering::Release);
    }
    Ok(())
}

pub struct Worker {
    cancel: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    stop: mpsc::SyncSender<()>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub fn start(data: &Path, account: &str) -> Result<Self> {
        if account.is_empty() || inoink::snapshot::is_sandbox(data) {
            return Err(denied());
        }
        let credentials = FileCredentials::for_account(data, account);
        let creds = credentials
            .load_credentials()?
            .ok_or(Error::NeedsAuthorization)?;
        if creds.user_id != account {
            return Err(Error::NeedsAuthorization);
        }
        let tokens: Arc<dyn TokenStore> = Arc::new(ReadOnlyTokens::new(Arc::new(credentials)));
        // Validate before starting, including when the access token has not expired.
        tokens.load()?.ok_or(Error::NeedsAuthorization)?;
        let cfg = creds.app_config();
        let failed = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(ReadTransport::new(
            Arc::new(UreqTransport::new()),
            &cfg,
            failed.clone(),
        )?);
        let clock = Arc::new(SystemClock);
        let api = ApiClient::new(cfg, transport, clock.clone(), tokens)?;
        let store = Store::open(&data.join("crosspoint.db"), account)?;
        let fetcher = Arc::new(UreqFetcher::new(
            inoink::content::images::BROWSER_USER_AGENT,
        ));
        let free_dir = data.to_path_buf();
        let mut engine = SyncEngine::new(
            store,
            api,
            cache(data, account),
            fetcher,
            clock,
            SyncConfig::default(),
        )
        .with_free_space(Arc::new(move || inoink::cache::free_space_of(&free_dir)));
        engine.recover()?;
        let previously_synced = engine.store.get_meta("crosspoint_synced")?.as_deref() == Some("1");
        let cancel = engine.cancel.clone();
        let ready = Arc::new(AtomicBool::new(previously_synced));
        let thread_ready = ready.clone();
        let (stop, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("crosspoint-sync".into())
            .spawn(move || {
                let mut reason = Reason::Launch;
                loop {
                    if engine.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    failed.store(false, Ordering::Relaxed);
                    let report = engine.run_cycle(reason);
                    let success = report.error.is_none()
                        && !report.skipped_interval
                        && !failed.load(Ordering::Relaxed)
                        && !engine.cancel.load(Ordering::Relaxed);
                    if record_success(&mut engine.store, &thread_ready, success).is_err() {
                        eprintln!("sync readiness could not be saved");
                    }
                    let status = match &report.error {
                        Some(SyncError::Offline) => "offline; catalog may be stale",
                        Some(SyncError::NeedsSignIn) => "sign-in required; catalog may be stale",
                        Some(SyncError::QuotaPaused { .. }) => "quota paused; catalog may be stale",
                        Some(SyncError::Other(_)) => "sync failed; catalog may be stale",
                        None if failed.load(Ordering::Relaxed) => {
                            "upstream failure; catalog may be stale"
                        }
                        None if report.skipped_interval => "sync deferred",
                        None => "sync completed",
                    };
                    eprintln!(
                        "{status} (fetched {}, cached {}, incomplete {})",
                        report.fetched,
                        report.cached,
                        report.incomplete.len()
                    );
                    match receiver.recv_timeout(INTERVAL) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => reason = Reason::Network,
                    }
                }
            })?;
        Ok(Self {
            cancel,
            ready,
            stop,
            thread,
        })
    }

    pub fn ready(&self) -> Arc<AtomicBool> {
        self.ready.clone()
    }

    pub fn shutdown(self) -> Result<()> {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.stop.try_send(());
        self.thread
            .join()
            .map_err(|_| Error::Data("Sync worker terminated unexpectedly.".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Fake(AtomicUsize);
    impl Transport for Fake {
        fn send(&self, _: &HttpRequest) -> Result<HttpResponse> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(HttpResponse {
                status: 200,
                body: br#"{"items":[]}"#.to_vec(),
                ..Default::default()
            })
        }
    }

    fn request(method: Method, url: String, body: Option<Body>) -> HttpRequest {
        HttpRequest {
            method,
            url,
            headers: vec![],
            body,
        }
    }

    #[test]
    fn full_cycle_reads_and_refresh_are_allowed_but_writes_are_not() {
        let mut cfg = AppConfig::new("client", "secret", "http://localhost/callback");
        cfg.base_url = "https://example.test/reader/api/0".into();
        cfg.token_url = "https://example.test/token".into();
        let fake = Arc::new(Fake::default());
        let guard =
            ReadTransport::new(fake.clone(), &cfg, Arc::new(AtomicBool::new(false))).unwrap();
        for path in [
            "/user-info",
            "/subscription/list",
            "/tag/list",
            "/unread-count",
            "/preference/stream/list",
            "/stream/items/ids?s=user%2F-%2Fstate%2Fcom.google%2Fstarred&n=1000",
            "/stream/contents/user%2F-%2Fstate%2Fcom.google%2Freading-list?n=100",
        ] {
            guard
                .send(&request(
                    Method::Get,
                    format!("{}{path}", cfg.base_url),
                    None,
                ))
                .unwrap();
        }
        let grant = |s: &str| Some(Body::Form(vec![("grant_type".into(), s.into())]));
        guard
            .send(&request(
                Method::Post,
                cfg.token_url.clone(),
                grant("refresh_token"),
            ))
            .unwrap();
        for req in [
            request(
                Method::Post,
                cfg.token_url.clone(),
                grant("authorization_code"),
            ),
            request(
                Method::Post,
                format!("{}/edit-tag", cfg.base_url),
                grant("refresh_token"),
            ),
            request(
                Method::Get,
                format!("{}/mark-all-as-read", cfg.base_url),
                None,
            ),
            request(
                Method::Get,
                format!("{}/stream/items/ids/extra?x=1", cfg.base_url),
                None,
            ),
            request(
                Method::Get,
                format!("{}/stream/items/ids?x=1#fragment", cfg.base_url),
                None,
            ),
            request(
                Method::Get,
                "https://evil.test/reader/api/0/stream/items/ids?x=1".into(),
                None,
            ),
        ] {
            assert!(matches!(guard.send(&req), Err(Error::PermissionDenied(_))));
        }
        assert_eq!(fake.0.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn readiness_persists_only_after_success_and_is_account_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("crosspoint.db");
        let mut store = Store::open(&db, "first").unwrap();
        let ready = AtomicBool::new(false);
        record_success(&mut store, &ready, false).unwrap();
        assert!(!ready.load(Ordering::Acquire));
        assert_eq!(store.get_meta("crosspoint_synced").unwrap(), None);
        record_success(&mut store, &ready, true).unwrap();
        record_success(&mut store, &ready, false).unwrap();
        assert!(ready.load(Ordering::Acquire));
        drop(store);
        assert_eq!(
            Store::open(&db, "first")
                .unwrap()
                .get_meta("crosspoint_synced")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            Store::open(&db, "second")
                .unwrap()
                .get_meta("crosspoint_synced")
                .unwrap(),
            None
        );
    }
}
