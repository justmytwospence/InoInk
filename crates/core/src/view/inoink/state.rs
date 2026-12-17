//! Application-owned InoInk state: the UI's database connection, the background sync handle
//! and what the status line shows. Network work runs on the sync and public-page workers.

use crate::settings::InoInkSettings;
use serde::{Deserialize, Serialize};
use crate::view::{Event, Hub};
use inoink::api::{ApiClient, SystemClock, UreqTransport};
use inoink::cache::{Cache, CacheConfig};
use inoink::content::images::UreqFetcher;
use inoink::accounts;
use inoink::credentials::FileCredentials;
use inoink::model::*;
use inoink::runtime::{self, Handle, Lifecycle, SyncStatus, Update};
use inoink::store::Store;
use inoink::sync::{SyncConfig, SyncEngine};
use inoink::web::{PageLoader, PageOptions};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Duration;

pub const DB_FILE: &str = "inoink.db";

/// What the Undo command reverts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undo {
    /// An Archive or a Remove from Archive.
    Archive(UndoId),
    /// A bulk selection that was applied.
    Bulk(i64),
}

/// The three tabs: every unread article, the sources they come from, and what was saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tab {
    /// The Newsfeed: every article.
    Newsfeed,
    /// Folders and feeds, each opening its own list.
    Browse,
    /// Saved: Read later, or the Archive, Web pages, Annotations or a tag.
    Saved,
}

impl Tab {
    /// The section's default view. Browse has none: it opens on its directory.
    pub fn root(self) -> Collection {
        match self {
            Tab::Newsfeed | Tab::Browse => Collection::All,
            Tab::Saved => Collection::Starred,
        }
    }

    /// The section a view belongs to.
    pub fn for_collection(c: &Collection) -> Tab {
        match c {
            Collection::All | Collection::Unread => Tab::Newsfeed,
            Collection::Feed(_) | Collection::Folder(_) | Collection::Monitoring(_) => Tab::Browse,
            Collection::Starred | Collection::Archived | Collection::SavedPages | Collection::Annotated | Collection::Tag(_) => Tab::Saved,
        }
    }
}

/// What the Browse tab lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Directory {
    /// Folders, then monitoring feeds.
    #[default]
    Folders,
    /// Every subscription.
    Feeds,
}

/// How an article that had to be downloaded first is shown once it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// On top of the list.
    Push,
    /// Instead of the article being read (continuing to the next one).
    Replace,
}

/// The articles of the list an article was opened from, in the order shown then.
#[derive(Clone, Debug)]
pub struct ReadingQueue {
    pub ids: Vec<ArticleId>,
    /// True when the list is Read later: finishing an article also removes its star.
    pub read_later: bool,
    /// Name of the list, for the position shown while reading ("Read later 3 of 12").
    pub label: String,
}

impl ReadingQueue {
    /// 1-based position of `id` and the length of the queue.
    pub fn position(&self, id: ArticleId) -> Option<(usize, usize)> {
        self.ids.iter().position(|i| *i == id).map(|p| (p + 1, self.ids.len()))
    }

    /// The article before `id`, if there is one.
    pub fn previous_before(&self, id: ArticleId) -> Option<ArticleId> {
        let p = self.ids.iter().position(|i| *i == id)?;
        p.checked_sub(1).and_then(|p| self.ids.get(p).copied())
    }

    /// The article after `id`, if there is one.
    pub fn next_after(&self, id: ArticleId) -> Option<ArticleId> {
        let p = self.ids.iter().position(|i| *i == id)?;
        self.ids.get(p + 1).copied()
    }
}

pub struct InoInk {
    pub data_dir: PathBuf,
    /// Snapshot previews never connect to Inoreader.
    pub sandbox: bool,
    pub account: String,
    /// The UI's connection. `None` while USB storage is shared.
    pub store: Option<Store>,
    /// The sync worker. `None` when not signed in (the app still reads what is cached).
    pub handle: Option<Handle>,
    pub status: SyncStatus,
    /// When the last sync finished this session, kept while later ones run or fail.
    pub last_sync: Option<i64>,
    pub cache: Cache,
    /// The section shown.
    pub tab: Tab,
    /// The article list shown: the section's default view, or the one chosen in its picker.
    pub collection: Collection,
    /// The section's picker is showing instead of the articles.
    pub show_categories: bool,
    /// What Browse's directory lists.
    pub directory: Directory,
    /// The list the open article came from, for "next article".
    pub queue: Option<ReadingQueue>,
    /// The last successful Archive or bulk action, until superseded or undone.
    pub last_undo: Option<Undo>,
    /// Refills requested after bulk mark-reads (the worker fetches at once).
    pub refills: u32,
    /// A one-line message for the next redraw of the list.
    pub notice: Option<String>,
    /// An article waiting for its content to be fetched online.
    pub opening: Option<(ArticleId, OpenMode)>,
    /// When `opening` was set.
    pub opening_at: Option<std::time::Instant>,
    /// Neighbours already queued for download this session.
    pub prefetched: std::collections::HashSet<ArticleId>,
    /// A linked page being fetched for the reading view.
    pub page_loader: Option<PageLoader>,
    page_generation: Cell<u64>,
    /// The next article opened starts on its last page (paging back from the first page of the following one).
    pub open_at_end: bool,
    /// The next article opened starts on its first page (its text was just replaced).
    pub open_at_start: bool,
    /// Services links can be sent to (Karakeep).
    pub share: inoink::share::ShareConfig,
    /// A link post whose comments are being fetched; they open when they arrive.
    pub opening_comments: Option<ArticleId>,
    pub settings: InoInkSettings,
    pub provision_error: Option<String>,
    /// How each enlarged image was last shown, for as long as the app runs.
    pub image_zoom: std::collections::HashMap<PathBuf, crate::view::inoink::image_view::ImageZoom>,
    /// The document an article was just switched from (article or comments): the one opened
    /// next shows Return to it.
    pub doc_return: Option<(ArticleId, crate::view::inoink::actions::DocKind)>,
    retiring: Option<Handle>,
    hub: Sender<Event>,
    /// Whether this run syncs at all (false for the emulator's offline fixtures).
    pub sync_enabled: bool,
    /// The phone setup page, while it is served.
    pub setup: Option<inoink::setup_server::SetupServer>,
    /// Numbers account changes; `apply` runs twice per event, so each id is acted on once.
    accounts_ids: Arc<std::sync::atomic::AtomicU64>,
    accounts_seen: u64,
}

fn cache_config(s: &InoInkSettings) -> CacheConfig {
    CacheConfig { budget_bytes: s.cache_budget_mb * 1024 * 1024, recent_unread_days: s.recent_unread_days, pinned_folders: s.pinned_folders.clone(), extract_stubs: true, ..Default::default() }
}

impl InoInk {
    /// Opens the data directory: imports provisioned credentials if present, opens the
    /// database and, when signed in, starts the sync worker. `hub` receives sync updates as
    /// [`Event::Sync`]. `online` is false for the emulator's offline fixtures. The worker takes
    /// the network as up from the start.
    pub fn open(settings: &InoInkSettings, hub: Sender<Event>, online: bool) -> Result<InoInk, String> {
        Self::open_with(settings, hub, online, online)
    }

    /// [`InoInk::open`] for the Kobo, where the network is not up yet: `network_up` false makes
    /// the worker wait for [`Lifecycle::NetworkUp`] (or ask for the Wi-Fi) before it syncs.
    pub fn open_with(settings: &InoInkSettings, hub: Sender<Event>, online: bool, network_up: bool) -> Result<InoInk, String> {
        let dir = settings.data_dir.clone();
        // Treat even an invalid marker as offline-only, before touching credentials or the DB.
        let sandbox = inoink::snapshot::is_sandbox(&dir);
        if sandbox && online {
            return Err("This preview sandbox is offline-only.".into());
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        let mut provision_error = None;
        if online {
            if let Err(e) = accounts::import_provisioned(&dir) {
                provision_error = Some(e.to_string());
            }
        }
        let share = if sandbox { Default::default() } else { inoink::share::load_config(&dir).unwrap_or_default() };
        let creds_store = FileCredentials::new(&dir);
        let creds = if sandbox { None } else { creds_store.load_credentials().ok().flatten() };
        let account = creds.as_ref().map(|c| c.user_id.clone()).filter(|u| !u.is_empty()).unwrap_or_else(|| "local".to_string());
        let db = dir.join(DB_FILE);
        let store = Store::open(&db, &account).map_err(|e| format!("can't open the database: {e}"))?;
        let cache = Cache::new(&dir.join("cache"), &account, cache_config(settings));
        let mut me = InoInk {
            data_dir: dir.clone(),
            sandbox,
            account: account.clone(),
            store: Some(store),
            handle: None,
            status: SyncStatus::Idle { last_sync: None },
            last_sync: None,
            cache,
            tab: Tab::Newsfeed,
            collection: Collection::All,
            show_categories: false,
            directory: Directory::Folders,
            queue: None,
            last_undo: None,
            refills: 0,
            notice: None,
            opening: None,
            opening_at: None,
            prefetched: std::collections::HashSet::new(),
            page_loader: None,
            page_generation: Cell::new(0),
            open_at_end: false,
            open_at_start: false,
            share,
            opening_comments: None,
            settings: settings.clone(),
            provision_error,
            image_zoom: std::collections::HashMap::new(),
            doc_return: None,
            retiring: None,
            hub: hub.clone(),
            sync_enabled: online,
            setup: None,
            accounts_ids: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            accounts_seen: 0,
        };
        me.load_ui_state();
        if let (true, Some(creds)) = (online, creds) {
            me.start_sync(creds.app_config(), &db, hub, network_up, &mut None)?;
        } else if online {
            me.status = SyncStatus::NeedsSignIn;
        }
        Ok(me)
    }

    fn start_sync(&mut self, cfg: inoink::api::AppConfig, db: &Path, hub: Sender<Event>, network_up: bool, previous: &mut Option<Handle>) -> Result<(), String> {
        let transport = Arc::new(UreqTransport::new());
        let clock = Arc::new(SystemClock);
        let api = ApiClient::new(cfg.clone(), transport, clock.clone(), Arc::new(FileCredentials::for_account(&self.data_dir, &self.account))).map_err(|e| e.to_string())?;
        let engine_store = Store::open(db, &self.account).map_err(|e| e.to_string())?;
        let cache = Cache::new(&self.data_dir.join("cache"), &self.account, cache_config(&self.settings));
        let fetcher = Arc::new(UreqFetcher::new(inoink::content::images::BROWSER_USER_AGENT));
        let free_dir = self.data_dir.clone();
        let mut engine = SyncEngine::new(engine_store, api, cache, fetcher, clock, SyncConfig::default())
            .with_free_space(Arc::new(move || inoink::cache::free_space_of(&free_dir)));
        if self.share.karakeep.is_some() {
            engine = engine.with_sharer(Arc::new(inoink::share::HttpSharer::new(self.share.clone(), Arc::new(UreqTransport::new()))));
        }
        let (utx, urx) = channel::<Update>();
        let account = self.account.clone();
        let db2 = db.to_path_buf();
        let reopen_account = account.clone();
        let opts = runtime::Options { wifi: self.settings.wifi_policy, online: network_up, ..Default::default() };
        std::thread::Builder::new()
            .name("inoink-updates".into())
            .spawn(move || {
                for u in urx {
                    if hub.send(Event::Sync(u)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let handle = runtime::start_with_predecessor(engine, &account, Box::new(move || Store::open(&db2, &reopen_account)), utx, opts, previous.take());
        self.handle = Some(handle);
        Ok(())
    }

    /// Reads the accounts again after they changed (a sign-in, a sign-out, the setup page): the
    /// old sync worker stops, the other account's data opens when the account differs, and a
    /// new worker starts when there is a sign-in.
    pub fn reload_accounts(&mut self, network_up: bool) -> Result<(), String> {
        self.cancel_pages();
        if self.sandbox {
            return Ok(());
        }
        let mut previous = self.handle.take().or_else(|| self.retiring.take());
        if let Some(handle) = &previous {
            handle.request_shutdown();
        }
        let dir = self.data_dir.clone();
        self.share = inoink::share::load_config(&dir).unwrap_or_default();
        let creds = FileCredentials::new(&dir).load_credentials().ok().flatten();
        let account = creds.as_ref().map(|c| c.user_id.clone()).filter(|u| !u.is_empty()).unwrap_or_else(|| "local".to_string());
        let db = dir.join(DB_FILE);
        if account != self.account {
            self.store = match Store::open(&db, &account) {
                Ok(store) => Some(store),
                Err(e) => {
                    self.retiring = previous;
                    return Err(format!("can't open the database: {e}"));
                }
            };
            self.cache = Cache::new(&dir.join("cache"), &account, cache_config(&self.settings));
            self.account = account;
            self.queue = None;
            self.last_undo = None;
            self.opening = None;
            self.prefetched.clear();
            self.last_sync = None;
            self.load_ui_state();
        }
        self.provision_error = None;
        if self.sync_enabled {
            match creds {
                Some(c) => {
                    self.status = SyncStatus::Idle { last_sync: None };
                    if let Err(e) = self.start_sync(c.app_config(), &db, self.hub.clone(), network_up, &mut previous) {
                        self.retiring = previous;
                        return Err(e);
                    }
                }
                None => self.status = SyncStatus::NeedsSignIn,
            }
        }
        self.retiring = previous;
        Ok(())
    }

    /// Serves the setup page on the Wi-Fi and returns its address.
    pub fn start_phone_setup(&mut self, ip: std::net::Ipv4Addr) -> Result<String, String> {
        let hub = self.hub.clone();
        let ids = self.accounts_ids.clone();
        let server = inoink::setup_server::SetupServer::start(inoink::setup_server::SetupOptions {
            data_dir: self.data_dir.clone(),
            host: ip,
            bind: std::net::Ipv4Addr::UNSPECIFIED,
            transport: Arc::new(UreqTransport::new()),
            clock: Arc::new(SystemClock),
            lifetime: Duration::from_secs(15 * 60),
            token: None,
            on_change: Box::new(move |m| {
                let id = ids.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let _ = hub.send(Event::Sync(Update::AccountsChanged(id, m)));
            }),
        })
        .map_err(|e| format!("Could not start the setup page: {e}"))?;
        let url = server.url().to_string();
        self.setup = Some(server);
        Ok(url)
    }

    fn load_ui_state(&mut self) {
        let Some(store) = self.store.as_ref() else { return };
        if let Ok(Some(t)) = store.get_meta("ui_tab") {
            if let Ok(t) = serde_json::from_str::<Tab>(&t) {
                self.tab = t;
            }
        }
        if let Ok(Some(c)) = store.get_meta("ui_collection") {
            if let Ok(c) = serde_json::from_str::<Collection>(&c) {
                self.collection = c;
            }
        }
        if let Ok(Some(v)) = store.get_meta("ui_picker") {
            self.show_categories = v == "1";
        }
        if let Ok(Some(d)) = store.get_meta("ui_directory") {
            if let Ok(d) = serde_json::from_str::<Directory>(&d) {
                self.directory = d;
            }
        }
        self.normalize_view();
    }

    /// A list belongs to its own tab; Browse without a list shows its directory, and only
    /// Saved has a picker over a list.
    fn normalize_view(&mut self) {
        if self.collection != Collection::All {
            self.tab = Tab::for_collection(&self.collection);
        } else if self.tab == Tab::Saved {
            self.collection = Collection::Starred;
            self.show_categories = false;
        }
        match self.tab {
            Tab::Newsfeed => self.show_categories = false,
            Tab::Browse if self.collection == Collection::All => self.show_categories = true,
            _ => {}
        }
    }

    fn persist_view(&mut self) {
        let (tab, collection, show, dir) = (self.tab, self.collection.clone(), self.show_categories, self.directory);
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_meta("ui_tab", &serde_json::to_string(&tab).unwrap_or_default());
            let _ = store.set_meta("ui_collection", &serde_json::to_string(&collection).unwrap_or_default());
            let _ = store.set_meta("ui_picker", if show { "1" } else { "0" });
            let _ = store.set_meta("ui_directory", &serde_json::to_string(&dir).unwrap_or_default());
        }
    }

    /// Switches section: to its default view, or Browse's directory.
    pub fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.collection = tab.root();
        self.show_categories = tab == Tab::Browse;
        self.persist_view();
    }

    /// Opens or closes Saved's picker. The other tabs have none to toggle.
    pub fn toggle_picker(&mut self) {
        if self.tab == Tab::Saved {
            self.show_categories = !self.show_categories;
            self.persist_view();
        }
    }

    /// Opens one view chosen in a picker (or a folder's feed menu).
    pub fn open_collection(&mut self, c: Collection) {
        self.tab = Tab::for_collection(&c);
        match c {
            Collection::Feed(_) => self.directory = Directory::Feeds,
            Collection::Folder(_) | Collection::Monitoring(_) => self.directory = Directory::Folders,
            _ => {}
        }
        self.collection = c;
        self.show_categories = false;
        self.persist_view();
    }

    /// Goes back from a narrowed view to the section's picker (Browse: its directory).
    pub fn show_category_list(&mut self) {
        self.show_categories = true;
        self.persist_view();
    }

    /// Shows Browse listing folders or feeds.
    pub fn set_directory(&mut self, d: Directory) {
        self.tab = Tab::Browse;
        self.directory = d;
        self.collection = Collection::All;
        self.show_categories = true;
        self.persist_view();
    }

    fn sort_key(&self) -> &'static str {
        match self.directory {
            Directory::Folders => "ui_category_sort",
            Directory::Feeds => "ui_feed_sort",
        }
    }

    /// The order of Browse's directory. Feeds have no Inoreader order: they default to A-Z.
    pub fn category_sort(&self) -> CategorySort {
        let stored = self.store.as_ref().and_then(|s| s.get_meta(self.sort_key()).ok().flatten()).and_then(|v| serde_json::from_str::<CategorySort>(&v).ok());
        match (self.directory, stored) {
            (Directory::Feeds, None | Some(CategorySort::Inoreader)) => CategorySort::Name,
            (_, s) => s.unwrap_or_default(),
        }
    }

    /// The orders Browse's current directory offers.
    pub fn category_sorts(&self) -> &'static [CategorySort] {
        match self.directory {
            Directory::Folders => &CategorySort::ALL,
            Directory::Feeds => &[CategorySort::Name, CategorySort::MostUnread],
        }
    }

    /// Whether the end-of-article popup last archived a saved article (so it preselects Archive).
    pub fn end_archive(&self) -> bool {
        self.store
            .as_ref()
            .and_then(|s| s.get_meta("ui_end_archive").ok().flatten())
            .and_then(|v| serde_json::from_str::<bool>(&v).ok())
            .unwrap_or(false)
    }

    pub fn set_end_archive(&mut self, v: bool) {
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_meta("ui_end_archive", &serde_json::to_string(&v).unwrap_or_default());
        }
    }

    pub fn set_category_sort(&mut self, s: CategorySort) {
        let key = self.sort_key();
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_meta(key, &serde_json::to_string(&s).unwrap_or_default());
        }
    }

    fn view_key(&self) -> String {
        format!("view2:{}", serde_json::to_string(&self.collection).unwrap_or_default())
    }

    /// The filter, group and sort chosen for the current list, or its default.
    pub fn view_options(&self) -> ViewOptions {
        self.store
            .as_ref()
            .and_then(|s| s.get_meta(&self.view_key()).ok().flatten())
            .and_then(|v| serde_json::from_str::<ViewOptions>(&v).ok())
            .unwrap_or_else(|| ViewOptions::default_for(&self.collection))
    }

    pub fn set_view_options(&mut self, v: ViewOptions) {
        let key = self.view_key();
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_meta(&key, &serde_json::to_string(&v).unwrap_or_default());
        }
    }

    pub fn store(&self) -> Option<&Store> {
        self.store.as_ref()
    }

    pub fn store_mut(&mut self) -> Option<&mut Store> {
        self.store.as_mut()
    }

    /// Tell the worker a local change was committed.
    pub fn changed(&self) {
        if let Some(h) = &self.handle {
            h.changed();
        }
    }

    /// Asks the worker to send pending changes and fetch the next articles now.
    pub fn request_refill(&mut self) {
        self.refills += 1;
        self.submit(runtime::Command::Refill);
    }

    pub fn submit(&self, cmd: runtime::Command) {
        if let Some(h) = &self.handle {
            h.submit(cmd);
        }
    }

    pub(crate) fn page_loader(&mut self, hub: &Hub) -> &PageLoader {
        self.page_loader.get_or_insert_with(|| {
            let hub = hub.clone();
            let fetcher = Arc::new(UreqFetcher::new(inoink::content::images::BROWSER_USER_AGENT));
            PageLoader::start(fetcher, PageOptions::default(), Arc::new(move |event| {
                hub.send(Event::WebPage(event)).ok();
            }))
        })
    }

    pub(crate) fn page_generation(&self) -> u64 {
        self.page_generation.get()
    }

    fn cancel_pages(&self) {
        // Invalidate even a Ready event already waiting in the UI queue.
        self.page_generation.set(self.page_generation.get().wrapping_add(1));
        if let Some(loader) = &self.page_loader {
            loader.cancel_all();
        }
    }

    pub fn lifecycle(&self, l: Lifecycle) {
        if matches!(l, Lifecycle::Suspend | Lifecycle::NetworkDown | Lifecycle::UsbShare) {
            self.cancel_pages();
        }
        if let Some(h) = &self.handle {
            h.set_lifecycle(l);
        }
    }

    /// Waits (bounded) for the worker to stop before suspend.
    pub fn quiesce(&self, deadline: Duration) -> bool {
        self.handle.as_ref().map(|h| h.quiesce(deadline)).unwrap_or(true)
    }

    /// USB mass storage is about to be shared: close every database handle.
    pub fn usb_share(&mut self) {
        self.lifecycle(Lifecycle::UsbShare);
        let _ = self.quiesce(Duration::from_secs(5));
        if let Some(s) = self.store.take() {
            let _ = s.checkpoint();
        }
    }

    pub fn usb_unshare(&mut self) {
        if self.store.is_none() {
            self.store = Store::open(&self.data_dir.join(DB_FILE), &self.account).ok();
        }
        self.lifecycle(Lifecycle::UsbUnshare);
    }

    pub fn pending(&self) -> usize {
        self.store.as_ref().and_then(|s| s.pending_count().ok()).unwrap_or(0)
    }

    /// Folds a worker update into the state. Returns true when lists should be redrawn.
    pub fn apply(&mut self, u: &Update) -> bool {
        match u {
            Update::Status(s) => {
                if let SyncStatus::Idle { last_sync: Some(t) } = s {
                    self.last_sync = Some(*t);
                }
                self.status = s.clone();
                false
            }
            Update::ArticlesChanged | Update::OrgChanged => true,
            Update::Cycle(rep) => {
                if !rep.cannot_unread.is_empty() {
                    self.notice = Some("Inoreader cannot mark this older article unread".into());
                }
                if rep.storage_paused {
                    self.notice = Some("Storage limit reached".into());
                }
                false
            }
            Update::Cached(..) | Update::CacheFailed(..) => true,
            Update::AccountsChanged(id, m) => {
                // Handled when first seen; the view's own call for the same event only redraws.
                if *id <= self.accounts_seen {
                    return *id == self.accounts_seen;
                }
                self.accounts_seen = *id;
                self.notice = Some(match self.reload_accounts(true) {
                    Ok(()) => m.clone(),
                    Err(e) => e,
                });
                true
            }
            Update::Notice(m) => {
                self.notice = Some(m.clone());
                true
            }
            _ => false,
        }
    }

    /// The status line shown in the list footer.
    pub fn status_text(&self) -> String {
        if self.sandbox {
            return "Snapshot sandbox · local changes only".into();
        }
        let pending = self.pending();
        let base = match &self.status {
            SyncStatus::Syncing => "Syncing".to_string(),
            SyncStatus::Idle { last_sync: Some(t) } => format!("Synced {}", ago_text(*t, inoink::util::now_secs())),
            SyncStatus::Idle { last_sync: None } => {
                if self.handle.is_some() {
                    "Ready".to_string()
                } else {
                    "Offline library".to_string()
                }
            }
            SyncStatus::Offline => "Offline".to_string(),
            SyncStatus::QuotaPaused { .. } => "Paused: daily limit reached".to_string(),
            SyncStatus::NeedsSignIn => "Sign in required".to_string(),
            SyncStatus::Error(_) => "Sync problem".to_string(),
            SyncStatus::Paused => "Sync paused".to_string(),
            SyncStatus::Connecting => "Turning on Wi-Fi".to_string(),
            SyncStatus::Stopped => format!("Sync stopped after {} failures: tap sync to retry", runtime::MAX_FAILURES),
        };
        if pending > 0 {
            format!("{base} \u{b7} {pending} to send")
        } else {
            base
        }
    }
}

/// How long ago `t` was, in words: "just now", "5 min ago", "2 h ago", "yesterday", then the date.
pub fn ago_text(t: i64, now: i64) -> String {
    use chrono::TimeZone;
    let d = now - t;
    if d < 60 {
        "just now".into()
    } else if d < 3600 {
        format!("{} min ago", d / 60)
    } else if d < 86_400 {
        format!("{} h ago", d / 3600)
    } else if d < 172_800 {
        "yesterday".into()
    } else {
        chrono::Local.timestamp_opt(t, 0).single().map(|d| d.format("%b %-d").to_string()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::ago_text;

    #[test]
    fn tabs_own_their_lists() {
        use super::Tab;
        use inoink::model::{Collection, StreamId};
        assert_eq!(Tab::Newsfeed.root(), Collection::All);
        assert_eq!(Tab::Saved.root(), Collection::Starred);
        assert_eq!(Tab::for_collection(&Collection::All), Tab::Newsfeed);
        assert_eq!(Tab::for_collection(&Collection::Folder("x".into())), Tab::Browse);
        assert_eq!(Tab::for_collection(&Collection::Feed(StreamId::new("feed/x"))), Tab::Browse);
        assert_eq!(Tab::for_collection(&Collection::Tag("x".into())), Tab::Saved);
    }

    #[test]
    fn ago_text_buckets() {
        let now = 1_800_000_000;
        assert_eq!(ago_text(now, now), "just now");
        assert_eq!(ago_text(now + 5, now), "just now");
        assert_eq!(ago_text(now - 59, now), "just now");
        assert_eq!(ago_text(now - 60, now), "1 min ago");
        assert_eq!(ago_text(now - 3599, now), "59 min ago");
        assert_eq!(ago_text(now - 3600, now), "1 h ago");
        assert_eq!(ago_text(now - 86_399, now), "23 h ago");
        assert_eq!(ago_text(now - 86_400, now), "yesterday");
        let older = ago_text(now - 172_800, now);
        assert!(!older.ends_with("ago") && !older.is_empty(), "{older}");
    }
}
