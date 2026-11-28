//! Synchronization engine: sends local intent, reconciles with the server, fetches missing
//! articles and caches content. It is plain blocking code driven by [`crate::runtime`]; every
//! step is bounded by the quota and can be cancelled between requests.

use crate::api::{ApiClient, Clock, ContentsParams, IdsParams, Priority, SubAction, SubscriptionEdit};
use crate::cache::{Cache, Control, SavedFullText};
use crate::content::images::Fetcher;
use crate::error::{Error, Result};
use crate::model::*;
use crate::store::{OrgOp, OutboxBatch, Store};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Saved articles looked at per pass for a missing full text (most are decided without a fetch).
const SAVED_SCAN: usize = 200;

#[derive(Clone, Debug)]
pub struct SyncConfig {
    pub batch_size: usize,
    /// Pages of 1000 ids per membership listing before the listing is called incomplete.
    pub id_page_cap: usize,
    pub starred_fetch_pages: usize,
    pub unread_fetch_pages: usize,
    /// Automatic cycles do not refresh or reconcile more often than this.
    pub min_interval_secs: i64,
    pub cache_per_cycle: usize,
    /// Saved teasers per pass whose original page is fetched.
    pub saved_full_text_per_cycle: usize,
    /// Pages of 100 articles read from the Annotated stream per refresh.
    pub annotated_pages: usize,
    /// Automatic cycles refresh annotations no more often than this.
    pub annotations_interval_secs: i64,
    /// Pages of 100 saved articles read to refresh their reading progress.
    pub progress_pages: usize,
    /// Automatic cycles refresh reading progress no more often than this.
    pub progress_interval_secs: i64,
    /// Subscriptions, folders and their order are re-read at most this often, unless the unread
    /// counts show a feed or folder that appeared or disappeared.
    pub org_interval_secs: i64,
    /// The same, for a sync the user asked for.
    pub org_interval_explicit_secs: i64,
    /// A membership whose unread count shows no change is not listed again, but never for
    /// longer than this.
    pub reconcile_max_age_secs: i64,
    /// Pages of 100 articles fetched from the Archive when its listing finds unknown ones.
    pub archived_fetch_pages: usize,
    /// Automatic cycles list the Archive no more often than this (unread-count does not report it).
    pub archive_interval_secs: i64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        SyncConfig {
            batch_size: crate::api::MAX_EDIT_IDS,
            id_page_cap: 10,
            starred_fetch_pages: 5,
            unread_fetch_pages: 3,
            min_interval_secs: 900,
            cache_per_cycle: 20,
            saved_full_text_per_cycle: 10,
            annotated_pages: 2,
            annotations_interval_secs: 21600,
            progress_pages: 2,
            progress_interval_secs: 3600,
            org_interval_secs: 21600,
            org_interval_explicit_secs: 3600,
            reconcile_max_age_secs: 21600,
            archived_fetch_pages: 5,
            archive_interval_secs: 21600,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Launch,
    Wake,
    Network,
    /// A local change was committed.
    Local,
    /// The user asked for it.
    Explicit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncError {
    Offline,
    NeedsSignIn,
    QuotaPaused { secs: u64 },
    Other(String),
}

impl SyncError {
    fn from(e: &Error) -> SyncError {
        match e {
            Error::Offline => SyncError::Offline,
            Error::NeedsAuthorization => SyncError::NeedsSignIn,
            Error::QuotaPaused { reset_after_secs } => SyncError::QuotaPaused { secs: *reset_after_secs },
            other => SyncError::Other(other.to_string()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CycleReport {
    pub sent_batches: usize,
    pub rejected: usize,
    /// Changes dropped because Inoreader cannot apply them (older than the feed's first item).
    pub cannot_unread: Vec<ArticleId>,
    pub org_done: usize,
    pub refreshed_org: bool,
    pub reconciled: Vec<&'static str>,
    pub incomplete: Vec<&'static str>,
    pub fetched: usize,
    /// Listed on the server but not retrievable within the page caps.
    pub missing: usize,
    pub cached: usize,
    pub storage_paused: bool,
    pub skipped_interval: bool,
    /// Memberships whose listing was skipped because the unread counts showed no change.
    pub unchanged: Vec<&'static str>,
    /// Inoreader API requests this pass sent.
    pub requests: u64,
    /// Links sent (or refused) to other services during this pass.
    pub shares: Vec<ShareResult>,
    pub web_page_errors: Vec<String>,
    pub error: Option<SyncError>,
}

/// What belonging to `stream` implies about an article object that does not say so itself:
/// Inoreader never lists the Archive among an article's categories.
fn implied_membership(stream: &StreamId) -> Option<Membership> {
    (stream.as_str() == STATE_ARCHIVED).then_some(Membership::Archived)
}

/// The outcome of sending one queued link.
#[derive(Clone, Debug, PartialEq)]
pub struct ShareResult {
    pub target: String,
    pub title: String,
    pub error: Option<String>,
}

pub struct SyncEngine {
    pub store: Store,
    api: ApiClient,
    cache: Cache,
    fetcher: Arc<dyn Fetcher>,
    cfg: SyncConfig,
    pub cancel: Arc<AtomicBool>,
    clock: Arc<dyn Clock>,
    sleep: Arc<dyn Fn(std::time::Duration) + Send + Sync>,
    free_space: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    sharer: Option<Arc<dyn crate::share::Sharer>>,
}

impl SyncEngine {
    pub fn new(
        store: Store,
        api: ApiClient,
        cache: Cache,
        fetcher: Arc<dyn Fetcher>,
        clock: Arc<dyn Clock>,
        cfg: SyncConfig,
    ) -> SyncEngine {
        SyncEngine {
            store,
            api,
            cache,
            fetcher,
            cfg,
            cancel: Arc::new(AtomicBool::new(false)),
            clock,
            sleep: Arc::new(std::thread::sleep),
            free_space: Arc::new(|| None),
            sharer: None,
        }
    }

    pub fn reload_tokens(&self) -> Result<()> {
        self.api.reload_tokens()
    }

    pub fn with_sleep(mut self, f: Arc<dyn Fn(std::time::Duration) + Send + Sync>) -> SyncEngine {
        self.sleep = f;
        self
    }

    /// Sends queued shares (Karakeep) with `s`.
    pub fn with_sharer(mut self, s: Arc<dyn crate::share::Sharer>) -> SyncEngine {
        self.sharer = Some(s);
        self
    }

    /// Sends queued links. A transient failure stops the pass and keeps the rest; a refusal is
    /// recorded and reported. Never touches the Inoreader quota.
    pub fn flush_shares(&mut self, rep: &mut CycleReport) -> Result<()> {
        use crate::share::ShareOutcome;
        let Some(sharer) = self.sharer.clone() else { return Ok(()) };
        for row in self.store.pending_shares(20)? {
            if self.cancelled() {
                break;
            }
            let label = if row.title.is_empty() { row.url.clone() } else { row.title.clone() };
            match sharer.share(&row.target, &row.url, &row.title) {
                ShareOutcome::Sent => {
                    self.store.share_sent(row.id)?;
                    rep.shares.push(ShareResult { target: row.target, title: label, error: None });
                }
                ShareOutcome::Retry(e) => {
                    self.store.share_retry(row.id, &e)?;
                    break;
                }
                ShareOutcome::Failed(e) => {
                    self.store.share_failed(row.id, &e)?;
                    rep.shares.push(ShareResult { target: row.target, title: label, error: Some(e) });
                }
            }
        }
        Ok(())
    }

    pub fn with_free_space(mut self, f: Arc<dyn Fn() -> Option<u64> + Send + Sync>) -> SyncEngine {
        self.free_space = f;
        self
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    pub fn fetcher(&self) -> Arc<dyn Fetcher> {
        self.fetcher.clone()
    }

    /// Retries one image the user tapped.
    pub fn retry_image(&mut self, id: ArticleId, name: &str, ctl: &Control, fetcher: &dyn Fetcher) -> Result<DownloadState> {
        self.cache.retry_asset(&mut self.store, fetcher, id, name, ctl)
    }

    fn control(&self) -> Control {
        let sleep = self.sleep.clone();
        let free = self.free_space.clone();
        Control { cancel: self.cancel.clone(), sleep: Box::new(move |d| sleep(d)), free_space: Box::new(move || free()) }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn api(&self, prio: Priority) -> ApiClient {
        self.api.with_priority(prio)
    }

    /// Startup recovery: resend anything that was in flight, reconcile uncertain organization
    /// operations and clean the content cache.
    pub fn recover(&mut self) -> Result<()> {
        self.store.recover_in_flight()?;
        self.store.recover_org()?;
        self.cache.recover(&mut self.store)?;
        if let Some(q) = self.store.get_meta("quota")? {
            self.api.restore_quota(&q);
        }
        Ok(())
    }

    fn save_quota(&mut self) {
        let _ = self.store.set_meta("quota", &self.api.quota_json());
    }

    // ---- outbox ---------------------------------------------------------------------------

    /// Sends pending per-article changes. Stops at the first transport/quota/auth error,
    /// leaving everything unsent still pending.
    pub fn flush_outbox(&mut self, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        let api = self.api.with_priority(prio);
        let batches = self.store.begin_send(self.cfg.batch_size)?;
        let mut stop: Option<Error> = None;
        for batch in batches {
            if stop.is_some() || self.cancelled() {
                self.store.release(&batch)?;
                continue;
            }
            for b in self.split_unsendable(batch, rep)? {
                if stop.is_some() {
                    self.store.release(&b)?;
                    continue;
                }
                match api.edit_tag(&b.articles(), b.add.as_ref(), b.remove.as_ref()) {
                    Ok(()) => {
                        self.store.acknowledge(&b)?;
                        rep.sent_batches += 1;
                    }
                    Err(Error::InvalidRequest(_)) => {
                        // The server refuses this request. It stays marked in flight (parked)
                        // so it is not hammered; recovery resends it after a restart.
                        rep.rejected += b.entries.len();
                    }
                    Err(e) => {
                        // Unknown outcomes are fine to resend: these are state setters.
                        self.store.release(&b)?;
                        stop = Some(e);
                    }
                }
            }
        }
        self.save_quota();
        match stop {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Drops "mark unread" for articles older than their feed's first item (Inoreader ignores
    /// those silently) and re-batches the remaining changes of affected articles separately.
    fn split_unsendable(&mut self, batch: OutboxBatch, rep: &mut CycleReport) -> Result<Vec<OutboxBatch>> {
        let mut rejected_articles = BTreeSet::new();
        for (a, m, desired, gen) in &batch.entries {
            if *m == Membership::Read && !*desired {
                if let Some(rec) = self.store.article_record(*a)? {
                    let first = self.store.subscription(&rec.origin_stream)?.map(|s| s.first_item_usec).unwrap_or(0);
                    if first > 0 && rec.timestamp_usec < first {
                        self.store.release(&OutboxBatch {
                            add: None,
                            remove: Some(Membership::Read),
                            entries: vec![(*a, m.clone(), *desired, *gen)],
                        })?;
                        self.store.reject_intent(*a, m, *gen)?;
                        rejected_articles.insert(*a);
                        rep.cannot_unread.push(*a);
                    }
                }
            }
        }
        if rejected_articles.is_empty() {
            return Ok(vec![batch]);
        }
        let mut whole = OutboxBatch { add: batch.add.clone(), remove: batch.remove.clone(), entries: vec![] };
        let mut singles = Vec::new();
        for e in batch.entries {
            if e.1 == Membership::Read && !e.2 && rejected_articles.contains(&e.0) {
                continue; // dropped above
            }
            if rejected_articles.contains(&e.0) {
                let (add, remove) = if e.2 { (Some(e.1.clone()), None) } else { (None, Some(e.1.clone())) };
                singles.push(OutboxBatch { add, remove, entries: vec![e] });
            } else {
                whole.entries.push(e);
            }
        }
        let mut out = Vec::new();
        if !whole.entries.is_empty() {
            out.push(whole);
        }
        out.extend(singles);
        Ok(out)
    }

    // ---- organization operations ------------------------------------------------------------

    fn run_org_op(&mut self, api: &ApiClient, op: &OrgOp) -> Result<()> {
        let v: serde_json::Value = serde_json::from_str(&op.payload)?;
        let s = |k: &str| v[k].as_str().map(String::from);
        match op.kind.as_str() {
            "subscription_edit" => {
                let action = match v["action"].as_str().unwrap_or("edit") {
                    "subscribe" => SubAction::Subscribe,
                    "unsubscribe" => SubAction::Unsubscribe,
                    _ => SubAction::Edit,
                };
                api.edit_subscription(&SubscriptionEdit {
                    action,
                    stream: StreamId::new(&s("stream").unwrap_or_default()),
                    title: s("title"),
                    add_folder: s("add_folder"),
                    remove_folder: s("remove_folder"),
                })
            }
            "quickadd" => {
                let r = api.quickadd(&s("feed").unwrap_or_default())?;
                if r.num_results == 0 {
                    Err(Error::InvalidRequest("no feed was found at that address".into()))
                } else {
                    Ok(())
                }
            }
            "rename_tag" => api.rename_tag(&StreamId::new(&s("source").unwrap_or_default()), &s("dest").unwrap_or_default()),
            "disable_tag" => api.disable_tag(&StreamId::new(&s("stream").unwrap_or_default())),
            "stream_order" => {
                let ids = crate::api::split_sort_ids(&s("ordering").unwrap_or_default());
                api.set_stream_order(&StreamId::new(&s("stream").unwrap_or_default()), &ids)
            }
            "active_search_create" => {
                let spec = crate::api::ActiveSearchSpec {
                    term: s("term").unwrap_or_default(),
                    filter_type: match v["filter_type"].as_str() {
                        Some("folder") => crate::api::FilterType::Folder,
                        Some("subscription") => crate::api::FilterType::Subscription,
                        _ => crate::api::FilterType::Public,
                    },
                    filter_id: s("filter_id"),
                    article_ids: v["article_ids"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().and_then(|x| ArticleId::parse(x).ok())).collect())
                        .unwrap_or_default(),
                    search_filters: s("search_filters"),
                    search_match: s("search_match"),
                    search_feed_popularity: s("search_feed_popularity"),
                };
                api.create_active_search(&spec).map(|_| ())
            }
            "active_search_delete" => api.delete_active_search(&StreamId::new(&s("id").unwrap_or_default())),
            other => Err(Error::InvalidRequest(format!("unknown operation {other}"))),
        }
    }

    /// Whether replaying `kind` after an unknown outcome could duplicate or break something.
    fn replay_safe(kind: &str) -> bool {
        matches!(kind, "subscription_edit" | "stream_order")
    }

    pub fn flush_org(&mut self, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        let api = self.api.with_priority(prio);
        let ops = self.store.pending_org()?;
        let mut stop: Option<Error> = None;
        let mut touched = false;
        for op in ops {
            if stop.is_some() || self.cancelled() {
                break;
            }
            if op.kind == "save_web_page" {
                let payload: serde_json::Value = serde_json::from_str(&op.payload)?;
                let url = payload["url"].as_str().unwrap_or_default();
                let mut callback_failed = false;
                let mut unclaimed = false;
                let mut cancelled_before_dispatch = false;
                let result = api.save_web_page_with_dispatch(url, |dispatching| {
                    let result = if dispatching {
                        // Token refresh can block after the loop's earlier cancellation check.
                        if self.cancelled() {
                            cancelled_before_dispatch = true;
                            return Err(Error::Offline);
                        }
                        self.store.claim_org(op.id).and_then(|claimed| {
                            if claimed {
                                Ok(())
                            } else {
                                unclaimed = true;
                                Err(Error::Storage("operation was not claimed".into()))
                            }
                        })
                    } else {
                        self.store.set_org_state(op.id, "pending", "")
                    };
                    callback_failed = result.is_err();
                    result
                });
                if cancelled_before_dispatch {
                    break;
                }
                if unclaimed {
                    continue;
                }
                if callback_failed {
                    return result.map(|_| ());
                }
                match result {
                    Ok(id) => {
                        self.store.acknowledge_web_page_save(op.id, id)?;
                        rep.org_done += 1;
                    }
                    Err(Error::UnknownOutcome(_)) => {
                        let message = "The page may have been saved. Check Read later before trying again.";
                        self.store.set_org_state(op.id, "failed", message)?;
                        rep.web_page_errors.push(message.into());
                    }
                    Err(Error::InvalidRequest(_)) | Err(Error::PermissionDenied(_)) | Err(Error::Unsupported(_)) => {
                        let message = "Could not save page to Read later: Inoreader refused the request.";
                        self.store.set_org_state(op.id, "failed", message)?;
                        rep.web_page_errors.push(message.into());
                    }
                    Err(e) => {
                        self.store.set_org_state(op.id, "pending", "")?;
                        stop = Some(e);
                    }
                }
                continue;
            }
            if !self.store.claim_org(op.id)? {
                continue;
            }
            match self.run_org_op(&api, &op) {
                Ok(()) => {
                    self.store.finish_org(op.id)?;
                    rep.org_done += 1;
                    touched = true;
                }
                Err(Error::InvalidRequest(m)) => {
                    self.store.set_org_state(op.id, "failed", &m)?;
                    touched = true;
                }
                Err(Error::UnknownOutcome(m)) => {
                    if Self::replay_safe(&op.kind) {
                        self.store.set_org_state(op.id, "pending", "")?;
                    } else if op.kind == "active_search_create" {
                        self.store.set_org_state(op.id, "failed", "The outcome is unknown. Check Monitoring before creating it again.")?;
                    } else {
                        self.store.set_org_state(op.id, "needs_reconciliation", &m)?;
                    }
                    stop = Some(Error::Offline);
                }
                Err(e) => {
                    // Nothing reached the server (offline, quota, auth) or it reported a
                    // transient failure: try again later.
                    self.store.set_org_state(op.id, "pending", "")?;
                    stop = Some(e);
                }
            }
        }
        if touched {
            // Read the server's organization again at the next refresh: it confirms what was
            // applied and restores what was rejected.
            self.store.set_meta("org_refreshed", "0")?;
        }
        self.save_quota();
        match stop {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Resolves operations whose outcome is unknown by inspecting authoritative listings.
    pub fn reconcile_org(&mut self, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        let mut uncertain = Vec::new();
        for op in self.store.org_ops()?.into_iter().filter(|o| o.state == "needs_reconciliation") {
            if op.kind == "save_web_page" {
                let message = "The page may have been saved. Check Read later before trying again.";
                self.store.set_org_state(op.id, "failed", message)?;
                rep.web_page_errors.push(message.into());
            } else {
                uncertain.push(op);
            }
        }
        if uncertain.is_empty() {
            return Ok(());
        }
        let api = self.api.with_priority(prio);
        let subs = api.subscriptions()?;
        let tags = api.tags()?;
        for op in uncertain {
            let v: serde_json::Value = serde_json::from_str(&op.payload)?;
            let has_tag = |id: &str| tags.iter().any(|t| t.id == normalize_user(id));
            let done = match op.kind.as_str() {
                "quickadd" => {
                    let feed = v["feed"].as_str().unwrap_or_default();
                    Some(subs.iter().any(|s| s.url == feed || s.id == format!("feed/{feed}") || s.id == feed))
                }
                "rename_tag" => {
                    let src = v["source"].as_str().unwrap_or_default();
                    let dest = StreamId::label(v["dest"].as_str().unwrap_or_default());
                    Some(has_tag(dest.as_str()) && !has_tag(src))
                }
                "disable_tag" => Some(!has_tag(v["stream"].as_str().unwrap_or_default())),
                "active_search_delete" => Some(!has_tag(v["id"].as_str().unwrap_or_default())),
                _ => None,
            };
            match done {
                Some(true) => self.store.finish_org(op.id)?,
                Some(false) => self.store.set_org_state(op.id, "pending", "")?,
                None => self.store.set_org_state(op.id, "failed", "The outcome is unknown.")?,
            }
        }
        Ok(())
    }

    // ---- refresh and reconciliation -----------------------------------------------------------

    /// Reads the unread counts (one request), then refreshes subscriptions, folders/tags and
    /// ordering when they are due or the counts list a different set of feeds and folders.
    /// The organization is not refreshed while local organization changes are unacknowledged
    /// (they would be overwritten by older data). Returns the counts and whether the
    /// organization was refreshed.
    pub fn refresh_organization(&mut self, prio: Priority) -> Result<(crate::api::UnreadCounts, bool)> {
        let api = self.api.with_priority(prio);
        let counts = api.unread_counts()?;
        self.store.set_unread_counts(&counts.counts)?;
        if let Some(max) = counts.max {
            self.store.set_meta("unread_max", &max.to_string())?;
        }
        if self.store.org_pending()? {
            return Ok((counts, false));
        }
        let interval = if prio == Priority::Explicit { self.cfg.org_interval_explicit_secs } else { self.cfg.org_interval_secs };
        let last = self.store.get_meta("org_refreshed")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        if self.clock.now() - last < interval && !self.streams_changed(&counts)? {
            return Ok((counts, false));
        }
        let subs = api.subscriptions()?;
        self.store.replace_subscriptions(&subs)?;
        let tags = api.tags()?;
        self.store.replace_tags(&tags)?;
        let prefs = api.stream_preferences()?;
        for (stream, ordering) in prefs {
            self.store.set_stream_order(&stream, &ordering)?;
        }
        self.store.set_meta("org_refreshed", &self.clock.now().to_string())?;
        Ok((counts, true))
    }

    /// The unread counts list every feed and folder: a different set than the stored one means
    /// something was followed, unfollowed, created, renamed or deleted elsewhere.
    fn streams_changed(&self, counts: &crate::api::UnreadCounts) -> Result<bool> {
        let relevant = |s: &str| s.starts_with("feed/") || s.starts_with("user/-/label/");
        let server: BTreeSet<&str> = counts.counts.iter().map(|(s, ..)| s.as_str()).filter(|s| relevant(s)).collect();
        let subs = self.store.subscriptions()?;
        let tags = self.store.tags()?;
        let local: BTreeSet<&str> =
            subs.iter().map(|s| s.id.as_str()).chain(tags.iter().map(|t| t.id.as_str())).filter(|s| relevant(s)).collect();
        Ok(server != local)
    }

    fn reconciled_key(m: &Membership) -> String {
        format!("reconciled:{}", m.key())
    }

    /// Whether listing `m` again can be skipped: the server's count for `stream` equals the
    /// articles stored with the listed value, its newest article is the one seen at the last
    /// complete listing, and that listing is recent enough.
    fn listing_unchanged(&self, m: &Membership, listed_value: bool, stream: &str, counts: &crate::api::UnreadCounts) -> Result<bool> {
        let Some(&(_, n, newest)) = counts.counts.iter().find(|(s, ..)| s == stream) else { return Ok(false) };
        // Capped counts say nothing.
        if counts.max.is_some_and(|max| n >= max) || n as usize >= self.cfg.id_page_cap * 1000 {
            return Ok(false);
        }
        let Some(last) = self.store.get_meta(&Self::reconciled_key(m))? else { return Ok(false) };
        let mut parts = last.split(' ').map(|p| p.parse::<i64>().ok());
        let (Some(Some(at)), Some(Some(seen_newest))) = (parts.next(), parts.next()) else { return Ok(false) };
        if self.clock.now() - at >= self.cfg.reconcile_max_age_secs || seen_newest != newest {
            return Ok(false);
        }
        Ok(self.store.articles_with(m, listed_value)?.len() as i64 == n)
    }

    /// Lists `m` on the server unless the unread counts show it unchanged, and fetches articles
    /// listed but not stored.
    #[allow(clippy::too_many_arguments)]
    fn sync_membership(
        &mut self,
        prio: Priority,
        name: &'static str,
        m: &Membership,
        listed_value: bool,
        params: IdsParams,
        fetch_exclude_read: bool,
        fetch_pages: usize,
        counts: &crate::api::UnreadCounts,
        rep: &mut CycleReport,
    ) -> Result<()> {
        let stream = params.stream.clone();
        if self.listing_unchanged(m, listed_value, stream.as_str(), counts)? {
            rep.unchanged.push(name);
            return Ok(());
        }
        let now = self.clock.now();
        let (unknown, complete) = self.reconcile_membership(prio, m, listed_value, params)?;
        rep.reconciled.push(name);
        if !complete {
            rep.incomplete.push(name);
        }
        let mut missing = 0;
        if !unknown.is_empty() {
            missing = self.fetch_wanted(prio, &stream, fetch_exclude_read, &unknown, fetch_pages, rep)?;
            rep.missing += missing;
        }
        if complete && missing == 0 {
            let newest = counts.counts.iter().find(|(s, ..)| *s == stream.as_str()).map(|c| c.2).unwrap_or(0);
            self.store.set_meta(&Self::reconciled_key(m), &format!("{now} {newest}"))?;
        }
        Ok(())
    }

    fn list_ids(&mut self, api: &ApiClient, run: i64, params: IdsParams) -> Result<(Vec<ArticleId>, bool)> {
        let mut unknown = Vec::new();
        let mut p = params;
        for _ in 0..self.cfg.id_page_cap {
            if self.cancelled() {
                return Ok((unknown, false));
            }
            let page = api.item_ids(&p)?;
            let ids: Vec<ArticleId> = page.refs.iter().map(|r| r.id).collect();
            unknown.extend(self.store.reconcile_page(run, &ids, page.continuation.as_deref())?);
            match page.continuation {
                Some(c) => p.continuation = Some(c),
                None => return Ok((unknown, true)),
            }
        }
        Ok((unknown, false))
    }

    /// Reconciles one membership against its server listing. Absence is only acted on after a
    /// complete listing *and* a second complete listing that agrees.
    pub fn reconcile_membership(
        &mut self,
        prio: Priority,
        key: &Membership,
        listed_value: bool,
        params: IdsParams,
    ) -> Result<(Vec<ArticleId>, bool)> {
        let api = self.api.with_priority(prio);
        let run = self.store.begin_reconcile(key, listed_value)?;
        let (unknown, complete) = match self.list_ids(&api, run, params.clone()) {
            Ok(r) => r,
            Err(e) => {
                self.store.finish_reconciliation(run, false)?;
                return Err(e);
            }
        };
        let candidates = self.store.finish_reconciliation(run, complete)?;
        if !candidates.is_empty() {
            let run2 = self.store.begin_reconcile(key, listed_value)?;
            let second = match self.list_ids(&api, run2, params) {
                Ok((_, true)) => self.store.finish_reconciliation(run2, true)?,
                Ok(_) => {
                    self.store.finish_reconciliation(run2, false)?;
                    return Ok((unknown, false));
                }
                Err(e) => {
                    self.store.finish_reconciliation(run2, false)?;
                    return Err(e);
                }
            };
            let again: BTreeSet<ArticleId> = second.into_iter().collect();
            let confirmed: Vec<ArticleId> = candidates.into_iter().filter(|c| again.contains(c)).collect();
            self.store.resolve_candidates(run2, &confirmed)?;
        }
        Ok((unknown, complete))
    }

    /// Pages `stream` newest-first, storing every article, until all `wanted` ids are found or
    /// the page cap is hit. Returns how many wanted articles were not found.
    pub fn fetch_wanted(
        &mut self,
        prio: Priority,
        stream: &StreamId,
        exclude_read: bool,
        wanted: &[ArticleId],
        max_pages: usize,
        rep: &mut CycleReport,
    ) -> Result<usize> {
        let api = self.api.with_priority(prio);
        let mut remaining: BTreeSet<ArticleId> = wanted.iter().copied().collect();
        let mut cont: Option<String> = None;
        for _ in 0..max_pages {
            if remaining.is_empty() || self.cancelled() {
                break;
            }
            let start_seq = self.store.seq()?;
            let page = api.contents(
                stream,
                &ContentsParams {
                    count: 100,
                    exclude_read,
                    continuation: cont.clone(),
                    annotations: true,
                    summaries: true,
                    progress: stream.as_str() == STATE_STARRED || stream.as_str() == STATE_ARCHIVED,
                    ..Default::default()
                },
            )?;
            for mut rec in page.items {
                self.strip_folder_labels(&mut rec)?;
                remaining.remove(&ArticleId(rec.id));
                self.store.upsert_article(&rec, start_seq)?;
                if let Some(m) = implied_membership(stream) {
                    self.store.observe(ArticleId(rec.id), &m, true, start_seq)?;
                }
                rep.fetched += 1;
            }
            match page.continuation {
                Some(c) => cont = Some(c),
                None => break,
            }
        }
        Ok(remaining.len())
    }

    fn refresh_saved_web_pages(&mut self, reason: Reason, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        let mut pending = self.store.web_pages_pending_contents()?;
        if pending.is_empty() {
            return Ok(());
        }
        let now = self.clock.now();
        let last = self.store.get_meta("saved_web_pages_contents_refreshed")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        if reason != Reason::Explicit && now - last < self.cfg.progress_interval_secs {
            return Ok(());
        }
        let api = self.api.with_priority(prio);
        let stream = StreamId::new(STATE_STARRED);
        let mut cont = self.store.get_meta("saved_web_pages_contents_cursor")?.filter(|s| !s.is_empty());
        let mut seen = BTreeSet::new();
        if let Some(c) = &cont {
            seen.insert(c.clone());
        }
        for _ in 0..self.cfg.starred_fetch_pages {
            if self.cancelled() {
                return Ok(());
            }
            let seq = self.store.seq()?;
            let page = match api.contents(
                &stream,
                &ContentsParams {
                    count: 100,
                    continuation: cont.clone(),
                    annotations: true,
                    summaries: true,
                    progress: true,
                    ..Default::default()
                },
            ) {
                Err(e @ Error::InvalidRequest(_)) if cont.is_some() => {
                    self.store.set_meta("saved_web_pages_contents_cursor", "")?;
                    self.store.set_meta("saved_web_pages_contents_refreshed", &now.to_string())?;
                    return Err(e);
                }
                result => result?,
            };
            for mut rec in page.items {
                self.strip_folder_labels(&mut rec)?;
                self.store.upsert_article(&rec, seq)?;
                pending.remove(&ArticleId(rec.id));
                rep.fetched += 1;
            }
            self.store.set_web_pages_pending_contents(&pending)?;
            cont = if pending.is_empty() { None } else { page.continuation };
            if let Some(c) = &cont {
                if !seen.insert(c.clone()) {
                    self.store.set_meta("saved_web_pages_contents_cursor", "")?;
                    self.store.set_meta("saved_web_pages_contents_refreshed", &now.to_string())?;
                    return Err(Error::Data("repeated saved pages continuation".into()));
                }
            }
            self.store.set_meta("saved_web_pages_contents_cursor", cont.as_deref().unwrap_or(""))?;
            if cont.is_none() {
                break;
            }
        }
        if !pending.is_empty() {
            rep.incomplete.push("saved pages");
        }
        self.store.set_meta("saved_web_pages_contents_refreshed", &now.to_string())?;
        Ok(())
    }

    /// Reads the Annotated stream so annotations made elsewhere replace the stored ones. Removed
    /// annotations are only dropped after the listing was read to its end.
    fn refresh_annotations(&mut self, reason: Reason, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        let now = self.clock.now();
        if reason != Reason::Explicit {
            let last = self.store.get_meta("annotations_refreshed")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            if now - last < self.cfg.annotations_interval_secs {
                return Ok(());
            }
        }
        let api = self.api.with_priority(prio);
        let stream = StreamId::new(STATE_ANNOTATED);
        let mut cont: Option<String> = None;
        let mut seen: BTreeSet<ArticleId> = BTreeSet::new();
        let mut complete = false;
        for _ in 0..self.cfg.annotated_pages {
            if self.cancelled() {
                return Ok(());
            }
            let start_seq = self.store.seq()?;
            let page = api.contents(
                &stream,
                &ContentsParams { count: 100, continuation: cont.clone(), annotations: true, summaries: true, ..Default::default() },
            )?;
            for mut rec in page.items {
                self.strip_folder_labels(&mut rec)?;
                seen.insert(ArticleId(rec.id));
                self.store.upsert_article(&rec, start_seq)?;
                rep.fetched += 1;
            }
            match page.continuation {
                Some(c) => cont = Some(c),
                None => {
                    complete = true;
                    break;
                }
            }
        }
        if complete {
            self.store.clear_remote_annotations_except(&seen)?;
        } else {
            rep.incomplete.push("annotated");
        }
        self.store.set_meta("annotations_refreshed", &now.to_string())?;
        rep.reconciled.push("annotated");
        Ok(())
    }

    /// Lists Inoreader's Archive (undocumented `user/-/state/com.google/archived`). Membership is
    /// never in an article's categories and unread-count does not report the stream, so it is
    /// listed on a sync you start, whenever the starred listing ran this cycle (archiving
    /// elsewhere changes Read later), and otherwise at most every `archive_interval_secs`.
    fn refresh_archive(&mut self, reason: Reason, prio: Priority, starred_listed: bool, rep: &mut CycleReport) -> Result<()> {
        let now = self.clock.now();
        if reason != Reason::Explicit && !starred_listed {
            let last = self.store.get_meta("archive_listed")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            if now - last < self.cfg.archive_interval_secs {
                return Ok(());
            }
        }
        let stream = StreamId::new(STATE_ARCHIVED);
        let (unknown, complete) = self.reconcile_membership(prio, &Membership::Archived, true, IdsParams::new(stream.clone()))?;
        rep.reconciled.push("archive");
        if !complete {
            rep.incomplete.push("archive");
        }
        if !unknown.is_empty() {
            let pages = self.cfg.archived_fetch_pages;
            rep.missing += self.fetch_wanted(prio, &stream, false, &unknown, pages, rep)?;
        }
        self.store.set_meta("archive_listed", &now.to_string())?;
        Ok(())
    }

    /// Reads up to `progress_pages` pages of `stream` with Inoreader's reading progress and
    /// stores them. Returns the articles seen and whether the listing was read to its end.
    fn read_progress(&mut self, prio: Priority, stream: &StreamId, rep: &mut CycleReport) -> Result<(BTreeSet<ArticleId>, bool)> {
        let api = self.api.with_priority(prio);
        let mut cont: Option<String> = None;
        let mut listed: BTreeSet<ArticleId> = BTreeSet::new();
        let mut complete = false;
        for _ in 0..self.cfg.progress_pages {
            if self.cancelled() {
                return Ok((listed, false));
            }
            let start_seq = self.store.seq()?;
            let page = api.contents(
                stream,
                &ContentsParams {
                    count: 100,
                    continuation: cont.clone(),
                    annotations: true,
                    summaries: true,
                    progress: true,
                    ..Default::default()
                },
            )?;
            for mut rec in page.items {
                self.strip_folder_labels(&mut rec)?;
                listed.insert(ArticleId(rec.id));
                self.store.upsert_article(&rec, start_seq)?;
                if let Some(m) = implied_membership(stream) {
                    self.store.observe(ArticleId(rec.id), &m, true, start_seq)?;
                }
                rep.fetched += 1;
            }
            match page.continuation {
                Some(c) => cont = Some(c),
                None => {
                    complete = true;
                    break;
                }
            }
        }
        Ok((listed, complete))
    }

    /// Re-reads the newest saved articles with Inoreader's reading progress (undocumented
    /// `progress=1` on the starred stream). Progress dropped elsewhere (the article was unsaved)
    /// is forgotten only after the listing was read to its end.
    fn refresh_progress(&mut self, reason: Reason, prio: Priority, counts: &crate::api::UnreadCounts, rep: &mut CycleReport) -> Result<()> {
        let now = self.clock.now();
        if reason != Reason::Explicit {
            let last = self.store.get_meta("progress_refreshed")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            if now - last < self.cfg.progress_interval_secs {
                return Ok(());
            }
        }
        let no_starred = counts.counts.iter().find(|(s, ..)| s == STATE_STARRED).is_some_and(|c| c.1 == 0);
        let any_archived = !self.store.articles_with(&Membership::Archived, true)?.is_empty();
        if no_starred && !any_archived {
            return Ok(());
        }
        if !no_starred {
            let (listed, complete) = self.read_progress(prio, &StreamId::new(STATE_STARRED), rep)?;
            if complete {
                self.store.reset_saved_progress_except(&listed)?;
            } else {
                rep.incomplete.push("progress");
            }
        }
        // Archived articles keep their progress too; the same read, when there are any.
        if any_archived {
            let (_, complete) = self.read_progress(prio, &StreamId::new(STATE_ARCHIVED), rep)?;
            if !complete && !rep.incomplete.contains(&"progress") {
                rep.incomplete.push("progress");
            }
        }
        self.store.set_meta("progress_refreshed", &now.to_string())?;
        rep.reconciled.push("progress");
        Ok(())
    }

    /// Folder names inherited from the feed are not user tags; drop them from `categories`.
    fn strip_folder_labels(&self, rec: &mut crate::store::ArticleRecord) -> Result<()> {
        if let Some(sub) = self.store.subscription(&rec.origin_stream)? {
            rec.categories.retain(|c| match normalize_user(c).strip_prefix("user/-/label/") {
                Some(n) => !sub.folders.iter().any(|f| f == n),
                None => true,
            });
        }
        Ok(())
    }

    /// Explicit historical browsing: stores one page of `collection` and returns the next
    /// continuation token, if any.
    pub fn browse(&mut self, collection: &Collection, continuation: Option<String>) -> Result<Option<String>> {
        let api = self.api.with_priority(Priority::Explicit);
        let start_seq = self.store.seq()?;
        let page = api.contents(
            &collection.stream_id(),
            &ContentsParams {
                count: 100,
                exclude_read: matches!(collection, Collection::Unread),
                continuation,
                annotations: true,
                summaries: true,
                progress: matches!(collection, Collection::Starred | Collection::Archived),
                ..Default::default()
            },
        )?;
        let stream = collection.stream_id();
        for mut rec in page.items {
            self.strip_folder_labels(&mut rec)?;
            self.store.upsert_article(&rec, start_seq)?;
            if let Some(m) = implied_membership(&stream) {
                self.store.observe(ArticleId(rec.id), &m, true, start_seq)?;
            }
        }
        self.save_quota();
        Ok(page.continuation)
    }

    /// Downloads content for the highest-priority uncached articles, then evicts to budget.
    pub fn cache_pending(&mut self, rep: &mut CycleReport) -> Result<()> {
        let plan = self.cache.plan_downloads(&mut self.store, self.clock.now())?;
        rep.storage_paused = plan.paused.is_some();
        self.download(plan.ids, rep);
        self.complete_saved(rep)?;
        self.cache.evict_to_budget(&mut self.store)?;
        Ok(())
    }

    fn download(&mut self, ids: Vec<ArticleId>, rep: &mut CycleReport) {
        let ctl = self.control();
        for id in ids.into_iter().take(self.cfg.cache_per_cycle) {
            if self.cancelled() {
                break;
            }
            match self.cache.cache_article(&mut self.store, self.fetcher.as_ref(), id, &ctl) {
                Ok(_) => rep.cached += 1,
                Err(Error::Storage(_)) => {
                    rep.storage_paused = true;
                    break;
                }
                Err(_) => {}
            }
        }
    }

    /// Fetches the original page of saved articles that were downloaded as teasers.
    fn complete_saved(&mut self, rep: &mut CycleReport) -> Result<()> {
        if rep.storage_paused {
            return Ok(());
        }
        let ctl = self.control();
        let mut fetched = 0;
        for id in self.store.saved_full_text_candidates(SAVED_SCAN)? {
            if self.cancelled() || fetched >= self.cfg.saved_full_text_per_cycle {
                break;
            }
            match self.cache.complete_saved(&mut self.store, self.fetcher.as_ref(), id, &ctl) {
                Ok(SavedFullText::Gained) => {
                    rep.cached += 1;
                    fetched += 1;
                }
                Ok(SavedFullText::NoGain) => fetched += 1,
                Ok(SavedFullText::NotTried) => {}
                Err(Error::Storage(_)) => {
                    rep.storage_paused = true;
                    break;
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The pass after a local change: saved articles are downloaded now, not at the next sync.
    fn cache_saved(&mut self, rep: &mut CycleReport) -> Result<()> {
        let plan = self.cache.plan_saved_downloads(&mut self.store)?;
        rep.storage_paused = plan.paused.is_some();
        if !rep.storage_paused {
            self.download(plan.ids, rep);
            self.complete_saved(rep)?;
        }
        Ok(())
    }

    /// Fetches the original page for `id` and publishes it as a new content version when it
    /// holds more text than the feed provided. Returns a user-facing outcome.
    pub fn extract_original(&mut self, id: ArticleId) -> Result<std::result::Result<DownloadState, String>> {
        use crate::content::extract::{extract_original, Extraction};
        let rec = self.store.article_record(id)?.ok_or_else(|| Error::InvalidRequest("unknown article".into()))?;
        let feed_text = crate::content::prepare_article(
            &rec.summary_html,
            None,
            &crate::content::ArticleMeta::default(),
            &crate::content::AssetMap::new(),
        )
        .text
        .chars()
        .count();
        let limits = self.cache.config().limits.clone();
        let outcome = match extract_original(self.fetcher.as_ref(), &rec.canonical_url, feed_text, &limits, &self.cancel) {
            Ok(o) => o,
            Err(Error::Retryable(why)) => {
                eprintln!("extract: {} failed: {why}", rec.canonical_url.split('/').nth(2).unwrap_or(""));
                return Ok(Err(format!("{why}; try again")));
            }
            Err(Error::Offline) => return Ok(Err("no network connection".into())),
            Err(e) => return Err(e),
        };
        match outcome {
            Extraction::Extracted { html, .. } => {
                let ctl = self.control();
                let st = self.cache.publish_extracted(&mut self.store, self.fetcher.as_ref(), id, &html, &rec.canonical_url, &ctl)?;
                Ok(Ok(st))
            }
            Extraction::Failed(why) => Ok(Err(why)),
        }
    }

    /// Re-downloads the comments of a Hacker News or Lobsters link post.
    pub fn refresh_comments(&mut self, id: ArticleId) -> Result<u32> {
        let ctl = self.control();
        self.cache.refresh_comments(&mut self.store, self.fetcher.as_ref(), id, &ctl)
    }

    /// Fetches one article's content now (the user opened it online).
    pub fn cache_now(&mut self, id: ArticleId) -> Result<DownloadState> {
        let ctl = self.control();
        self.cache.cache_article(&mut self.store, self.fetcher.as_ref(), id, &ctl)
    }

    // ---- the cycle ---------------------------------------------------------------------------

    fn due(&self) -> bool {
        let last = self.store.get_meta("last_cycle").ok().flatten().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        self.clock.now() - last >= self.cfg.min_interval_secs
    }

    /// One synchronization pass. Never panics on network trouble: problems end the pass and are
    /// reported; everything unsent stays pending.
    pub fn run_cycle(&mut self, reason: Reason) -> CycleReport {
        let mut rep = CycleReport::default();
        let prio = if reason == Reason::Explicit { Priority::Explicit } else { Priority::Background };
        let before = self.api.requests_sent();
        if let Err(e) = self.cycle_inner(reason, prio, &mut rep) {
            rep.error = Some(SyncError::from(&e));
        }
        rep.requests = self.api.requests_sent() - before;
        if reason != Reason::Local && !rep.skipped_interval {
            let _ = self.store.set_meta("last_sync_requests", &rep.requests.to_string());
        }
        self.save_quota();
        rep
    }

    fn cycle_inner(&mut self, reason: Reason, prio: Priority, rep: &mut CycleReport) -> Result<()> {
        // Shares first: they use another service, so Inoreader's quota or sign-in never blocks them.
        self.flush_shares(rep)?;
        // Writes next: local intent is the most valuable thing to get to the server.
        self.reconcile_org(prio, rep)?;
        self.flush_org(prio, rep)?;
        self.flush_outbox(prio, rep)?;
        let saved_content_failed = self.refresh_saved_web_pages(reason, prio, rep).is_err();
        if saved_content_failed {
            if !rep.incomplete.contains(&"saved pages") {
                rep.incomplete.push("saved pages");
            }
            rep.web_page_errors.push("The page was saved, but its content could not be downloaded. Sync again to retry.".into());
        }
        if reason == Reason::Local {
            return self.cache_saved(rep);
        }
        if reason != Reason::Explicit && !self.due() {
            rep.skipped_interval = true;
            return self.cache_pending(rep);
        }
        if self.cancelled() {
            return Ok(());
        }
        self.store.set_meta("last_cycle", &self.clock.now().to_string())?;
        let (counts, refreshed) = self.refresh_organization(prio)?;
        rep.refreshed_org = refreshed;

        // Starred first: it must include old articles regardless of publication time.
        let mut starred = IdsParams::new(StreamId::new(STATE_STARRED));
        starred.only_starred = true;
        starred.direct_ids = false;
        let pages = self.cfg.starred_fetch_pages;
        let starred = self.sync_membership(prio, "starred", &Membership::Starred, true, starred, false, pages, &counts, rep);
        // These stages also read starred contents. Don't turn a saved-content outage into a
        // failed cycle that prevents unrelated unread articles from syncing and caching.
        if starred.is_err() && saved_content_failed {
            if !rep.incomplete.contains(&"starred") {
                rep.incomplete.push("starred");
            }
        } else {
            starred?;
        }

        // Unread: ids not marked read.
        let mut unread = IdsParams::new(StreamId::new(STATE_READING_LIST));
        unread.exclude_read = true;
        let pages = self.cfg.unread_fetch_pages;
        self.sync_membership(prio, "unread", &Membership::Read, false, unread, true, pages, &counts, rep)?;
        // A failed annotation refresh must not stop downloads; its error is still reported.
        let starred_listed = rep.reconciled.contains(&"starred");
        let archived = self.refresh_archive(reason, prio, starred_listed, rep);
        let refreshed = self.refresh_annotations(reason, prio, rep);
        let mut progressed = self.refresh_progress(reason, prio, &counts, rep);
        if progressed.is_err() && saved_content_failed {
            if !rep.incomplete.contains(&"progress") {
                rep.incomplete.push("progress");
            }
            progressed = Ok(());
        }
        self.cache_pending(rep)?;
        refreshed.and(progressed).and(archived)
    }
}
