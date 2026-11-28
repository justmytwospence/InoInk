//! Independent, bounded, credential-free linked-page loading.
use crate::content::extract::try_extract_reading_page;
use crate::content::images::{is_blocked_url, normalize_raster_image, Fetched, Fetcher, ImageLimits};
use crate::content::math;
use crate::content::sanitize::{prepare_reading_page_with_limit, MAX_READING_ASSETS, MAX_READING_URL_BYTES};
use crate::content::{ArticleMeta, AssetMap, AssetState};
use crate::error::Error;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId(pub u64);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageStage {
    Connecting,
    Extracting,
    Images { done: usize, total: usize },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFailure {
    Offline,
    Cancelled,
    Timeout,
    BlockedAddress,
    HttpsRequired,
    Refused,
    UnsupportedContent,
    TooLarge,
    NotReadable,
    RenderFailed,
    Other,
}
impl PageFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Offline => "Network unavailable.",
            Self::Cancelled => "Loading cancelled.",
            Self::Timeout => "The page timed out.",
            Self::BlockedAddress => "This address cannot be opened here.",
            Self::HttpsRequired => "Only HTTPS pages can be opened here.",
            Self::Refused => "The site refused access.",
            Self::UnsupportedContent => "The page is not HTML.",
            Self::TooLarge => "The page is too large.",
            Self::NotReadable => "Not enough readable text.",
            Self::RenderFailed => "The page could not be displayed.",
            Self::Other => "The page could not be loaded.",
        }
    }
}
#[derive(Clone, Debug)]
pub struct PageDocument {
    pub requested_url: String,
    pub final_url: String,
    pub title: String,
    pub html: String,
    pub assets: Arc<BTreeMap<String, Vec<u8>>>,
    pub missing_images: usize,
}
#[derive(Clone, Debug)]
pub enum PageEvent {
    Progress(RequestId, PageStage),
    Ready(RequestId, Arc<PageDocument>),
    Failed(RequestId, PageFailure),
    Cancelled(RequestId),
}
#[derive(Clone, Debug)]
pub struct PageOptions {
    pub max_page_bytes: usize,
    pub max_redirects: usize,
    pub max_assets: usize,
    pub max_image_bytes: usize,
    /// Aggregate image download budget; responses with unknown encoded length may charge their cap.
    pub max_fetched_bytes: usize,
    pub max_normalized_bytes: usize,
    pub max_pixels: u64,
    pub max_width: u32,
    pub max_height: u32,
    pub network_timeout: Duration,
    pub image_timeout: Duration,
}
impl Default for PageOptions {
    fn default() -> Self {
        Self {
            max_page_bytes: 4 * 1024 * 1024,
            max_redirects: 5,
            max_assets: MAX_READING_ASSETS,
            max_image_bytes: 2 * 1024 * 1024,
            max_fetched_bytes: 8 * 1024 * 1024,
            max_normalized_bytes: 8 * 1024 * 1024,
            max_pixels: 8_000_000,
            max_width: 1800,
            max_height: 2400,
            network_timeout: Duration::from_secs(30),
            image_timeout: Duration::from_secs(10),
        }
    }
}
fn check_cancel(cancel: &AtomicBool) -> Result<(), PageFailure> {
    if cancel.load(Ordering::Acquire) {
        Err(PageFailure::Cancelled)
    } else {
        Ok(())
    }
}
fn validate(url: &Url) -> Result<(), PageFailure> {
    if url.as_str().len() > MAX_READING_URL_BYTES || url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(PageFailure::BlockedAddress);
    }
    if url.scheme() != "https" {
        return Err(PageFailure::HttpsRequired);
    }
    if is_blocked_url(url) {
        return Err(PageFailure::BlockedAddress);
    }
    Ok(())
}
fn map_error(e: Error) -> PageFailure {
    match e {
        Error::Offline => PageFailure::Offline,
        Error::Unsupported(_) => PageFailure::TooLarge,
        Error::Retryable(s) if s.to_ascii_lowercase().contains("time") => PageFailure::Timeout,
        _ => PageFailure::Other,
    }
}
struct FetchBudget {
    deadline: Instant,
    max_bytes: usize,
    received: usize,
}

impl FetchBudget {
    fn new(deadline: Instant, max_bytes: usize) -> Self {
        Self { deadline, max_bytes, received: 0 }
    }
}

fn fetch(
    fetcher: &dyn Fetcher,
    mut url: Url,
    max_redirects: usize,
    budget: &mut FetchBudget,
    cancel: &AtomicBool,
    now: &dyn Fn() -> Instant,
) -> Result<(Url, Fetched), PageFailure> {
    url.set_fragment(None);
    for hop in 0..=max_redirects {
        check_cancel(cancel)?;
        validate(&url)?;
        let timeout = budget.deadline.checked_duration_since(now()).filter(|d| !d.is_zero()).ok_or(PageFailure::Timeout)?;
        let remaining = budget.max_bytes.saturating_sub(budget.received);
        let response = fetcher.get_with_timeout_counted(&url, remaining, timeout, &mut budget.received);
        check_cancel(cancel)?;
        if now() >= budget.deadline {
            return Err(PageFailure::Timeout);
        }
        let response = response.map_err(map_error)?;
        if budget.received > budget.max_bytes {
            return Err(PageFailure::TooLarge);
        }
        match response.status {
            200..=299 => return Ok((url, response)),
            301 | 302 | 303 | 307 | 308 if hop < max_redirects => {
                let location = response.location.ok_or(PageFailure::Other)?;
                let authority = location.split_once("://").map(|(_, a)| a).or_else(|| location.strip_prefix("//"));
                if authority.is_some_and(|a| a.split(['/', '?', '#']).next().unwrap_or("").contains('@')) {
                    return Err(PageFailure::BlockedAddress);
                }
                url = url.join(&location).map_err(|_| PageFailure::Other)?;
                url.set_fragment(None);
            }
            401 | 403 => return Err(PageFailure::Refused),
            408 => return Err(PageFailure::Timeout),
            _ => return Err(PageFailure::Other),
        }
    }
    Err(PageFailure::Other)
}

pub fn load_page(
    fetcher: &dyn Fetcher,
    url: &str,
    options: &PageOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(PageStage),
) -> Result<PageDocument, PageFailure> {
    load_page_with_clock(fetcher, url, options, cancel, progress, &Instant::now)
}

fn load_page_with_clock(
    fetcher: &dyn Fetcher,
    url: &str,
    options: &PageOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(PageStage),
    now: &dyn Fn() -> Instant,
) -> Result<PageDocument, PageFailure> {
    check_cancel(cancel)?;
    // URL parsers discard empty userinfo, so reject an explicit '@' in the authority too.
    let authority = url.trim().split_once("://").map(|(_, a)| a.split(['/', '?', '#']).next().unwrap_or(""));
    if url.trim().len() > MAX_READING_URL_BYTES || authority.is_none_or(|a| a.contains('@')) {
        return Err(PageFailure::BlockedAddress);
    }
    let requested = Url::parse(url.trim()).map_err(|_| PageFailure::BlockedAddress)?;
    validate(&requested)?;
    let deadline = now().checked_add(options.network_timeout).ok_or(PageFailure::Timeout)?;
    progress(PageStage::Connecting);
    let mut budget = FetchBudget::new(deadline, options.max_page_bytes);
    let (final_url, response) = fetch(fetcher, requested.clone(), options.max_redirects, &mut budget, cancel, now)?;
    let mime = response.content_type.as_deref().unwrap_or("").split(';').next().unwrap_or("").trim();
    if !mime.eq_ignore_ascii_case("text/html") && !mime.eq_ignore_ascii_case("application/xhtml+xml") {
        return Err(PageFailure::UnsupportedContent);
    }
    check_cancel(cancel)?;
    progress(PageStage::Extracting);
    check_cancel(cancel)?;
    let page = try_extract_reading_page(&String::from_utf8_lossy(&response.body));
    drop(response);
    check_cancel(cancel)?;
    let page = page.map_err(map_error)?.ok_or(PageFailure::NotReadable)?;
    let title = page.title.unwrap_or_else(|| final_url.host_str().unwrap_or("Page").to_string());
    let meta = ArticleMeta {
        title: title.clone(),
        source: final_url.host_str().unwrap_or("").into(),
        url: requested.to_string(),
        ..Default::default()
    };
    let mut states = AssetMap::new();
    check_cancel(cancel)?;
    let discovery = prepare_reading_page_with_limit(&page.html, final_url.as_str(), &meta, &states, options.max_assets)
        .map(|(article, prose_chars)| (article.assets, prose_chars));
    check_cancel(cancel)?;
    let (refs, prose_chars) = discovery.ok_or(PageFailure::TooLarge)?;
    // Extraction can see prose behind markup that the renderer's sanitizer drops.
    if prose_chars < page.min_prose_chars {
        return Err(PageFailure::NotReadable);
    }
    let total = refs.len();
    let mut assets = BTreeMap::new();
    let mut fetched_left = options.max_fetched_bytes;
    let mut normalized_bytes = 0usize;
    let limits = ImageLimits {
        max_bytes: options.max_image_bytes,
        max_pixels: options.max_pixels,
        max_width: options.max_width,
        max_height: options.max_height,
        max_redirects: options.max_redirects,
        attempts: 1,
    };
    if total > 0 {
        progress(PageStage::Images { done: 0, total });
    }
    for (i, asset) in refs.iter().enumerate() {
        check_cancel(cancel)?;
        let mut state = AssetState::Failed;
        let started = now();
        if started < deadline {
            if let Some((mode, tex)) = math::parse_math_url(&asset.url) {
                if let Ok(rendered) = math::render(tex, mode) {
                    let metrics = format!("{:.4} {:.4}\n", rendered.width_em, rendered.depth_em).into_bytes();
                    let size = rendered.png.len().saturating_add(metrics.len());
                    let dimensions = image::ImageReader::new(std::io::Cursor::new(&rendered.png))
                        .with_guessed_format()
                        .ok()
                        .and_then(|r| r.into_dimensions().ok());
                    if size <= options.max_image_bytes
                        && dimensions.is_some_and(|(w, h)| {
                            w <= options.max_width && h <= options.max_height && u64::from(w) * u64::from(h) <= options.max_pixels
                        })
                        && normalized_bytes.saturating_add(size) <= options.max_normalized_bytes
                    {
                        let file = format!("{}.png", asset.name);
                        assets.insert(format!("assets/{file}"), rendered.png);
                        assets.insert(format!("assets/{}.math", asset.name), metrics);
                        normalized_bytes += size;
                        state = AssetState::Formula { file, width_em: rendered.width_em, depth_em: rendered.depth_em };
                    }
                }
            } else if let Ok(url) = Url::parse(&asset.url) {
                let cap = options.max_image_bytes.min(fetched_left);
                if cap > 0 {
                    let image_deadline = started.checked_add(options.image_timeout).unwrap_or(deadline).min(deadline);
                    let mut budget = FetchBudget::new(image_deadline, cap);
                    let result = fetch(fetcher, url, options.max_redirects, &mut budget, cancel, now);
                    fetched_left = fetched_left.saturating_sub(budget.received);
                    match result {
                        Ok((_, response)) => {
                            if let Ok(normalized) = normalize_raster_image(&response.body, &limits) {
                                let size = normalized.bytes.len();
                                if normalized_bytes.saturating_add(size) <= options.max_normalized_bytes {
                                    let file = format!("{}.{}", asset.name, normalized.ext);
                                    assets.insert(format!("assets/{file}"), normalized.bytes);
                                    normalized_bytes += size;
                                    state = AssetState::Done(file);
                                }
                            }
                        }
                        Err(PageFailure::Cancelled) => return Err(PageFailure::Cancelled),
                        Err(_) => {}
                    }
                }
            }
        }
        states.insert(asset.name.clone(), state);
        progress(PageStage::Images { done: i + 1, total });
    }
    check_cancel(cancel)?;
    let prepared = prepare_reading_page_with_limit(&page.html, final_url.as_str(), &meta, &states, 0);
    check_cancel(cancel)?;
    let (prepared, _) = prepared.ok_or(PageFailure::TooLarge)?;
    Ok(PageDocument {
        requested_url: requested.to_string(),
        final_url: final_url.to_string(),
        title,
        html: prepared.html,
        assets: Arc::new(assets),
        missing_images: prepared.placeholders,
    })
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
struct Job {
    id: RequestId,
    url: String,
    cancel: Arc<AtomicBool>,
}
#[derive(Default)]
struct State {
    active: Option<(RequestId, Arc<AtomicBool>)>,
    pending: Option<Job>,
    shutdown: bool,
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    emit: Arc<dyn Fn(PageEvent) + Send + Sync>,
}
pub struct PageLoader {
    shared: Arc<Shared>,
}
impl PageLoader {
    pub fn start(fetcher: Arc<dyn Fetcher>, options: PageOptions, emit: Arc<dyn Fn(PageEvent) + Send + Sync>) -> Self {
        let shared = Arc::new(Shared { state: Mutex::new(State::default()), wake: Condvar::new(), emit });
        let worker = shared.clone();
        std::thread::spawn(move || loop {
            let job = {
                let mut state = worker.state.lock().unwrap();
                while state.pending.is_none() && !state.shutdown {
                    state = worker.wake.wait(state).unwrap();
                }
                if state.shutdown {
                    break;
                }
                let job = state.pending.take().unwrap();
                state.active = Some((job.id, job.cancel.clone()));
                job
            };
            let result = load_page(&*fetcher, &job.url, &options, &job.cancel, &|stage| {
                if !job.cancel.load(Ordering::Acquire) {
                    (worker.emit)(PageEvent::Progress(job.id, stage));
                }
            });
            let publish = {
                let mut state = worker.state.lock().unwrap();
                // Claim the terminal event under the same lock as cancellation. Once removed,
                // this job can no longer be cancelled, even while the callback is delivering it.
                state.active = None;
                !state.shutdown && !job.cancel.load(Ordering::Acquire)
            };
            if publish {
                match result {
                    Ok(page) => (worker.emit)(PageEvent::Ready(job.id, Arc::new(page))),
                    Err(PageFailure::Cancelled) => (worker.emit)(PageEvent::Cancelled(job.id)),
                    Err(e) => (worker.emit)(PageEvent::Failed(job.id, e)),
                }
            }
        });
        Self { shared }
    }
    pub fn load(&self, url: String) -> RequestId {
        let id = RequestId(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let cancelled = {
            let mut state = self.shared.state.lock().unwrap();
            let mut ids = Vec::new();
            if let Some((id, flag)) = &state.active {
                if !flag.swap(true, Ordering::AcqRel) {
                    ids.push(*id);
                }
            }
            if let Some(job) = state.pending.take() {
                if !job.cancel.swap(true, Ordering::AcqRel) {
                    ids.push(job.id);
                }
            }
            state.pending = Some(Job { id, url, cancel: Arc::new(AtomicBool::new(false)) });
            ids
        };
        for id in cancelled {
            (self.shared.emit)(PageEvent::Cancelled(id));
        }
        self.shared.wake.notify_one();
        id
    }
    pub fn cancel(&self, id: RequestId) {
        let mut state = self.shared.state.lock().unwrap();
        let mut cancelled = false;
        if let Some((active, flag)) = &state.active {
            if *active == id {
                cancelled = !flag.swap(true, Ordering::AcqRel);
            }
        }
        if state.pending.as_ref().is_some_and(|j| j.id == id) {
            let job = state.pending.take().unwrap();
            cancelled |= !job.cancel.swap(true, Ordering::AcqRel);
        }
        drop(state);
        if cancelled {
            (self.shared.emit)(PageEvent::Cancelled(id));
        }
    }
    pub fn cancel_all(&self) {
        let ids = {
            let state = self.shared.state.lock().unwrap();
            [state.active.as_ref().map(|a| a.0), state.pending.as_ref().map(|j| j.id)]
        };
        for id in ids.into_iter().flatten() {
            self.cancel(id);
        }
    }
}
impl Drop for PageLoader {
    fn drop(&mut self) {
        self.cancel_all();
        let mut state = self.shared.state.lock().unwrap();
        state.shutdown = true;
        self.shared.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_deadline_is_shared_by_all_redirect_hops() {
        struct RedirectingImage {
            elapsed_secs: AtomicU64,
            requests: Mutex<Vec<(String, Duration)>>,
        }

        impl Fetcher for RedirectingImage {
            fn get(&self, _: &Url, _: usize) -> crate::error::Result<Fetched> {
                unreachable!("the linked-page loader requests a timeout")
            }

            fn get_with_timeout(&self, url: &Url, _: usize, timeout: Duration) -> crate::error::Result<Fetched> {
                self.requests.lock().unwrap().push((url.path().to_string(), timeout));
                let reply = match url.path() {
                    "/page" => {
                        self.elapsed_secs.fetch_add(3, Ordering::Relaxed);
                        let prose = "The reader should preserve this paragraph. ".repeat(6);
                        let body = format!("<article><p>{prose}</p><img src='/first'><img src='/next'></article>");
                        Fetched { status: 200, content_type: Some("text/html".into()), body: body.into_bytes(), ..Default::default() }
                    }
                    "/first" => {
                        self.elapsed_secs.fetch_add(6, Ordering::Relaxed);
                        Fetched { status: 302, location: Some("/second".into()), ..Default::default() }
                    }
                    "/second" => {
                        self.elapsed_secs.fetch_add(4, Ordering::Relaxed);
                        Fetched { status: 302, location: Some("/too-late".into()), ..Default::default() }
                    }
                    "/next" => Fetched { status: 404, ..Default::default() },
                    path => panic!("unexpected request: {path}"),
                };
                Ok(reply)
            }
        }

        let fetcher = RedirectingImage { elapsed_secs: AtomicU64::new(0), requests: Mutex::new(Vec::new()) };
        let start = Instant::now();
        let now = || start + Duration::from_secs(fetcher.elapsed_secs.load(Ordering::Relaxed));
        let page =
            load_page_with_clock(&fetcher, "https://site.example/page", &PageOptions::default(), &AtomicBool::new(false), &|_| {}, &now)
                .unwrap();
        assert_eq!(page.missing_images, 2);
        assert_eq!(
            fetcher.requests.into_inner().unwrap(),
            [("/page", 30), ("/first", 10), ("/second", 4), ("/next", 10)].map(|(path, secs)| (path.into(), Duration::from_secs(secs)))
        );
    }
}
