use crate::catalog::{self, CatalogQuery};
use crate::pairing::{self, Device};
use axum::body::Body;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};
use inoink::cache::Cache;
use inoink::model::ArticleQuery;
use inoink::store::Store;
use inoink::{Error, Result};
use serde_json::json;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout_at, Duration, Instant};
use tokio_stream::wrappers::ReceiverStream;

type HttpResult<T> = std::result::Result<T, StatusCode>;

#[derive(Clone)]
pub(crate) struct AppState {
    store: Arc<Mutex<Store>>,
    cache: Arc<Cache>,
    data: Arc<PathBuf>,
    account: Arc<str>,
    ready: Arc<AtomicBool>,
    requests: Arc<Semaphore>,
    export: Arc<Semaphore>,
}

impl AppState {
    pub(crate) fn new(
        cache: Cache,
        store: Store,
        data: PathBuf,
        account: String,
        ready: Arc<AtomicBool>,
    ) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            cache: Arc::new(cache),
            data: Arc::new(data),
            account: account.into(),
            ready,
            requests: Arc::new(Semaphore::new(4)),
            export: Arc::new(Semaphore::new(1)),
        }
    }

    async fn with_store<T: Send + 'static>(
        &self,
        auth: Auth,
        f: impl FnOnce(&mut Store, Device) -> HttpResult<T> + Send + 'static,
    ) -> HttpResult<T> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let _permit = auth.permit;
            let mut store = store.lock().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            f(&mut store, auth.device)
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    }
}

pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/lists", get(lists))
        .route("/v1/catalog", get(items))
        .route("/v1/books/{file}", get(book))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .layer(middleware::from_fn(no_store))
        .with_state(state)
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Clone)]
struct Auth {
    device: Device,
    // A disconnected client must not let still-running blocking work exceed the pool.
    permit: Arc<OwnedSemaphorePermit>,
}

async fn authenticate(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> HttpResult<Response> {
    let permit = Arc::new(
        Arc::clone(&state.requests)
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    let token = {
        let mut auth = request.headers().get_all(header::AUTHORIZATION).iter();
        auth.next()
            .filter(|v| v.len() == 7 + 16 + 1 + 64)
            .and_then(|v| v.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .filter(|_| auth.next().is_none())
            .ok_or(StatusCode::UNAUTHORIZED)?
            .to_owned()
    };
    let auth_permit = Arc::clone(&permit);
    let device = tokio::task::spawn_blocking(move || {
        let _permit = auth_permit;
        pairing::authenticate(&state.data, &state.account, &token)
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .map_err(|error| match error {
        Error::NeedsAuthorization | Error::PermissionDenied(_) | Error::InvalidRequest(_) => {
            StatusCode::UNAUTHORIZED
        }
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    request.extensions_mut().insert(Auth { device, permit });
    Ok(next.run(request).await)
}

async fn lists(
    State(state): State<AppState>,
    Extension(auth): Extension<Auth>,
) -> HttpResult<Json<serde_json::Value>> {
    let lists = state
        .with_store(auth, |store, _| {
            catalog::lists(store).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })
        .await?;
    Ok(Json(json!({"lists": lists})))
}

async fn items(
    State(state): State<AppState>,
    Extension(auth): Extension<Auth>,
    query: std::result::Result<Query<CatalogQuery>, axum::extract::rejection::QueryRejection>,
) -> HttpResult<Json<serde_json::Value>> {
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let ready = Arc::clone(&state.ready);
    let items = state
        .with_store(auth, move |store, device| {
            let items = catalog::catalog(store, &device, query).map_err(|error| match error {
                catalog::CatalogError::Invalid => StatusCode::BAD_REQUEST,
                catalog::CatalogError::NotFound => StatusCode::NOT_FOUND,
                catalog::CatalogError::Store => StatusCode::SERVICE_UNAVAILABLE,
            })?;
            if items.is_empty()
                && !ready.load(Ordering::Acquire)
                && store
                    .query_articles(&ArticleQuery {
                        limit: 1,
                        ..ArticleQuery::default()
                    })
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                    .items
                    .is_empty()
            {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Ok(items)
        })
        .await?;
    Ok(Json(json!({"items": items})))
}

async fn book(
    State(state): State<AppState>,
    Extension(auth): Extension<Auth>,
    Path(file): Path<String>,
    uri: Uri,
) -> HttpResult<impl IntoResponse> {
    if uri.path() != format!("/v1/books/{file}") {
        return Err(StatusCode::NOT_FOUND);
    }
    let id = file.strip_suffix(".epub").ok_or(StatusCode::NOT_FOUND)?;
    let article = catalog::parse_book_id(&auth.device, id).ok_or(StatusCode::NOT_FOUND)?;
    let id = id.to_owned();
    let cache = Arc::clone(&state.cache);
    let permit = Arc::clone(&state.export)
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (epub, permit) = state
        .with_store(auth, move |store, _| {
            if !store
                .has_article(article)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            {
                return Err(StatusCode::NOT_FOUND);
            }
            let epub =
                crate::epub::export(store, &cache, article, &id).map_err(|error| match error {
                    Error::Unsupported(_) => StatusCode::PAYLOAD_TOO_LARGE,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                })?;
            Ok((epub, permit))
        })
        .await?;
    let headers = [
        (header::CONTENT_TYPE, "application/epub+zip".to_owned()),
        (header::CONTENT_LENGTH, epub.len().to_string()),
    ];
    Ok((
        headers,
        transfer(epub, permit, Instant::now() + Duration::from_secs(60)),
    ))
}

fn transfer(epub: Vec<u8>, permit: OwnedSemaphorePermit, deadline: Instant) -> Body {
    let (sender, receiver) =
        mpsc::channel::<std::result::Result<Vec<u8>, std::convert::Infallible>>(1);
    tokio::spawn(async move {
        let _permit = permit;
        for chunk in epub.chunks(64 * 1024) {
            if Instant::now() >= deadline {
                return;
            }
            let Ok(Ok(slot)) = timeout_at(deadline, sender.reserve()).await else {
                return;
            };
            let chunk = chunk.to_vec();
            if Instant::now() >= deadline {
                return;
            }
            slot.send(Ok(chunk));
        }
        // The final queued chunk still belongs to this transfer until it is consumed.
        let _ = timeout_at(deadline, sender.reserve()).await;
    });
    Body::from_stream(ReceiverStream::new(receiver))
}

pub(crate) async fn serve(listen: SocketAddr, state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    println!("CrossPoint companion listening on {listen} (trusted network only).");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use inoink::store::ArticleRecord;
    use tower::ServiceExt;

    #[tokio::test]
    async fn routed_book_capacity_canonical_paths_and_duplicate_auth() {
        let data = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let origin = pairing::parse_origin("http://127.0.0.1:8787").unwrap();
        let id = pairing::pair(data.path(), "account", &origin, out.path()).unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.path().join("inoink/config.json")).unwrap())
                .unwrap();
        let token = config["token"].as_str().unwrap();
        let mut store = Store::open_in_memory("account").unwrap();
        store
            .upsert_article(
                &ArticleRecord {
                    id: 1,
                    title: "Article".into(),
                    summary_html: "<p>Content</p>".into(),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let state = AppState::new(
            crate::worker::cache(data.path(), "account"),
            store,
            data.path().to_owned(),
            "account".into(),
            Arc::new(AtomicBool::new(true)),
        );
        let app = router(state.clone());
        let auth = format!("Bearer {token}");
        let request = |path: &str| {
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, &auth)
                .body(Body::empty())
                .unwrap()
        };
        let duplicate = Request::builder()
            .uri("/v1/lists")
            .header(header::AUTHORIZATION, &auth)
            .header(header::AUTHORIZATION, &auth)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(duplicate).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let book = format!("/v1/books/{id}-0000000000000001.epub");
        let alias = format!(
            "/v1/books/%{:02X}{}-0000000000000001.epub",
            id.as_bytes()[0],
            &id[1..]
        );
        assert_eq!(
            app.clone().oneshot(request(&alias)).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let response = app.clone().oneshot(request(&book)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            app.clone().oneshot(request(&book)).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            app.clone()
                .oneshot(request("/v1/catalog?list=unread&offset=0&limit=9"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        drop(response);
        let permit = state.export.acquire().await.unwrap();
        drop(permit);
        assert_eq!(
            app.oneshot(request(&book)).await.unwrap().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn transfer_holds_capacity_until_consumed_or_dropped() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        let body = transfer(
            vec![0; 128 * 1024],
            permit,
            Instant::now() + Duration::from_secs(60),
        );
        tokio::task::yield_now().await;
        assert!(Arc::clone(&semaphore).try_acquire_owned().is_err());
        drop(body);
        let permit = semaphore.acquire().await.unwrap();
        drop(permit);

        let permit = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        let body = transfer(
            vec![0; 128 * 1024],
            permit,
            Instant::now() + Duration::from_secs(60),
        );
        assert_eq!(
            axum::body::to_bytes(body, usize::MAX).await.unwrap().len(),
            128 * 1024
        );
        assert!(semaphore.acquire().await.is_ok());
    }

    #[tokio::test]
    async fn expired_transfer_never_enqueues_a_chunk() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        let body = transfer(vec![7; 1024], permit, Instant::now());
        assert!(axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap()
            .is_empty());
        assert!(semaphore.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn stalled_transfer_expires() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        let _body = transfer(vec![0; 128 * 1024], permit, Instant::now());
        assert!(semaphore.acquire().await.is_ok());
    }
}
