use super::*;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use inoink::credentials::Credentials;
use inoink::store::{ArticleRecord, Store};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn credentials(user_id: &str) -> Credentials {
    Credentials {
        client_id: "client".into(),
        client_secret: "sensitive-client".into(),
        redirect_uri: "https://example.org/callback".into(),
        access_token: "sensitive-access".into(),
        refresh_token: "sensitive-refresh".into(),
        expires_at: 1_900_000_000,
        scope: "read".into(),
        user_id: user_id.into(),
        user_name: "Reader".into(),
    }
}

fn data_dir() -> TempDir {
    let data = tempfile::tempdir().unwrap();
    fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700)).unwrap();
    FileCredentials::new(data.path())
        .save_credentials(&credentials("A"))
        .unwrap();
    data
}

struct Fixture {
    data: TempDir,
    id: String,
    token: String,
    app: axum::Router,
    ready: Arc<AtomicBool>,
}

impl Fixture {
    fn new() -> Self {
        let data = data_dir();
        let out = tempfile::tempdir().unwrap();
        let user = account(data.path()).unwrap();
        let origin = pairing::parse_origin("http://192.168.1.2:8787").unwrap();
        let id = pairing::pair(data.path(), &user, &origin, out.path()).unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(out.path().join("inoink/config.json")).unwrap())
                .unwrap();
        let token = config["token"].as_str().unwrap().to_owned();
        let ready = Arc::new(AtomicBool::new(false));
        let store = Store::open(&data.path().join("crosspoint.db"), &user).unwrap();
        let app = http::router(http::AppState::new(
            worker::cache(data.path(), &user),
            store,
            data.path().to_owned(),
            user,
            ready.clone(),
        ));
        Self {
            data,
            id,
            token,
            app,
            ready,
        }
    }

    fn seed(&self) {
        let mut store = Store::open(&self.data.path().join("crosspoint.db"), "A").unwrap();
        store
            .upsert_article(
                &ArticleRecord {
                    id: u64::MAX,
                    title: "An & Article".into(),
                    origin_title: "Example".into(),
                    origin_stream: "feed/https://example.org/feed".into(),
                    summary_html: "<p>Portable hello.</p>".into(),
                    canonical_url: "https://example.org/article".into(),
                    raw_json: "{}".into(),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        authenticated: bool,
    ) -> axum::response::Response {
        let mut request = Request::builder().method(method).uri(path);
        if authenticated {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        }
        self.app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }
}

#[test]
fn command_and_account_preflight() {
    for address in [
        "0.0.0.0:8787",
        "[::]:8787",
        "1.1.1.1:8787",
        "127.0.0.1:0",
        "example.org:80",
    ] {
        assert!(listen_addr(address).is_err());
    }
    assert!(listen_addr("127.0.0.1:8787").is_ok());
    assert!(listen_addr("10.5.0.10:8787").is_ok());
    let duplicate = ["--data", "first", "--data", "second"].map(str::to_owned);
    assert!(flags(&duplicate, &["--data"]).is_err());
    let data = data_dir();
    assert_eq!(account(data.path()).unwrap(), "A");
    let credentials_store = FileCredentials::new(data.path());
    credentials_store
        .save_credentials(&credentials("B"))
        .unwrap();
    assert!(account(data.path()).is_err());
    credentials_store
        .save_credentials(&Credentials {
            scope: "read write".into(),
            ..credentials("A")
        })
        .unwrap();
    assert!(matches!(
        account(data.path()),
        Err(Error::PermissionDenied(_))
    ));
    assert!(run(&["pair", "--mark-read"].map(str::to_owned)).is_err());
    fs::write(data.path().join("inoink.db"), []).unwrap();
    assert!(verify_data(data.path()).is_err());
}

#[test]
fn revoke_durability_warning_does_not_print_error_details() {
    let error = Error::UnknownOutcome("private pairing details".into());
    let message = command_error_message(Some("revoke"), &error);
    assert!(message.contains("revocation may not survive a restart"));
    assert!(message.contains("Rerun the same revoke command"));
    assert!(!message.contains("private"));
    assert!(!command_error_message(Some("serve"), &error).contains("revocation"));
}

#[test]
fn setup_and_serve_share_the_private_directory_lock() {
    let data = tempfile::tempdir().unwrap();
    fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let lock = lock_data(data.path()).unwrap();
    assert!(setup_binding(data.path()).unwrap().is_none());
    assert!(lock_data(data.path()).is_err());
    drop(lock);
    let lock = lock_data(data.path()).unwrap();
    drop(lock);
    let path = data.path().join("serve.lock");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(data.path().join("missing"), &path).unwrap();
    assert!(lock_data(data.path()).is_err());
    assert!(!data.path().join("missing").exists());
}

#[test]
fn locked_directory_survives_ancestor_retarget() {
    const CHILD: &str = "INOINK_TEST_PINNED_DATA_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Only the real single-command process changes cwd. Isolate that here so parallel
        // tests never see it, and use an explicit retarget rather than a timed race.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::locked_directory_survives_ancestor_retarget",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    use std::os::unix::fs::symlink;
    let cwd = std::env::current_dir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first/data");
    let second = root.path().join("second/data");
    for dir in [&first, &second] {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let ancestor = root.path().join("ancestor");
    symlink(first.parent().unwrap(), &ancestor).unwrap();
    let data = enter_data(&ancestor.join("data")).unwrap();
    let _lock = lock_data(data).unwrap();
    let prior = setup_binding(data).unwrap();
    fs::remove_file(&ancestor).unwrap();
    symlink(second.parent().unwrap(), &ancestor).unwrap();
    assert_eq!(setup_binding(&ancestor.join("data")).unwrap(), None);
    save_setup_credentials(data, prior.as_deref(), &credentials("A")).unwrap();
    let user = account(data).unwrap();
    Store::open(&data.join("crosspoint.db"), &user).unwrap();
    assert!(matches!(
        serve(&first, "127.0.0.1:8787".parse().unwrap()),
        Err(Error::InvalidRequest(message)) if message.contains("already serving or setting up")
    ));
    for name in [
        "serve.lock",
        "account.sha256",
        "credentials.json",
        "crosspoint.db",
    ] {
        assert!(
            first.join(name).is_file(),
            "missing from pinned directory: {name}"
        );
    }
    assert_eq!(fs::read_dir(second).unwrap().count(), 0);
    std::env::set_current_dir(cwd).unwrap();
}

#[test]
fn setup_rejects_unsafe_credentials_and_obeys_a_marker_without_credentials() {
    let data = data_dir();
    let _lock = lock_data(data.path()).unwrap();
    let path = data.path().join("credentials.json");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(setup_binding(data.path()).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let digest = setup_binding(data.path()).unwrap().unwrap();
    bind_account(data.path(), &digest).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(
        setup_binding(data.path()).unwrap().as_deref(),
        Some(digest.as_str())
    );
    assert!(save_setup_credentials(data.path(), Some(&digest), &credentials("B")).is_err());
    assert!(!path.exists());
    save_setup_credentials(data.path(), Some(&digest), &credentials("A")).unwrap();
    assert_eq!(account(data.path()).unwrap(), "A");
}

#[tokio::test]
async fn authorization_precedes_query_and_revocation_takes_effect() {
    let fixture = Fixture::new();
    let malformed = "/v1/catalog?list=unread&offset=nope&limit=9";
    let response = fixture.request("GET", malformed, false).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        fixture.request("GET", malformed, true).await.status(),
        StatusCode::BAD_REQUEST
    );
    let response = fixture.request("GET", "/v1/lists", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["lists"][1]["title"], "Read later");
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains(&fixture.token) && !text.contains("sensitive-"));
    assert_eq!(
        fixture.request("POST", "/v1/events", true).await.status(),
        StatusCode::NOT_FOUND
    );
    pairing::revoke(fixture.data.path(), &fixture.id).unwrap();
    assert_eq!(
        fixture.request("GET", "/v1/lists", true).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn rejects_duplicate_reader_authorization_and_write_enabled_pairing() {
    let fixture = Fixture::new();
    let bearer = format!("Bearer {}", fixture.token);
    let malformed = Request::builder()
        .uri("/v1/lists")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        fixture
            .app
            .clone()
            .oneshot(malformed)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let path = fixture
        .data
        .path()
        .join("devices")
        .join(format!("{}.json", fixture.id));
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["mark_read"] = serde_json::Value::Bool(true);
    fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(
        fixture.request("GET", "/v1/lists", true).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn offline_catalog_and_download_use_local_store_only() {
    let fixture = Fixture::new();
    let catalog = "/v1/catalog?list=unread&offset=0&limit=9";
    assert_eq!(
        fixture.request("GET", catalog, true).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture.ready.store(true, Ordering::Release);
    let empty = fixture.request("GET", catalog, true).await;
    let bytes = to_bytes(empty.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["items"],
        serde_json::json!([])
    );
    fixture.ready.store(false, Ordering::Release);
    fixture.seed();
    let response = fixture.request("GET", catalog, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let items: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = format!("{}-ffffffffffffffff", fixture.id);
    assert_eq!(items["items"][0]["id"], id);
    let response = fixture
        .request("GET", &format!("/v1/books/{id}.epub"), true)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/epub+zip"
    );
    let size: usize = response.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(body.len(), size);
    assert!(zip::ZipArchive::new(std::io::Cursor::new(body)).is_ok());
    let encoded = format!("/v1/books/{}-%66fffffffffffffff.epub", fixture.id);
    assert_eq!(
        fixture.request("GET", &encoded, true).await.status(),
        StatusCode::NOT_FOUND
    );
    let other = "/v1/books/0000000000000000-ffffffffffffffff.epub";
    assert_eq!(
        fixture.request("GET", other, true).await.status(),
        StatusCode::NOT_FOUND
    );
    let missing = format!("/v1/books/{}-0000000000000001.epub", fixture.id);
    assert_eq!(
        fixture.request("GET", &missing, true).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request("GET", "/v1/catalog?list=unknown&offset=0&limit=9", true)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request("GET", "/v1/catalog?q=test&offset=0&limit=99", true)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}
