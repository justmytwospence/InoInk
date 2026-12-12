use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const LONG_ID_PREFIX: &str = "tag:google.com,2005:reader/item/";
pub const STATE_READ: &str = "user/-/state/com.google/read";
pub const STATE_STARRED: &str = "user/-/state/com.google/starred";
pub const STATE_ARCHIVED: &str = "user/-/state/com.google/archived";
pub const STATE_SAVED: &str = "user/-/state/com.google/saved-web-pages";
pub const STATE_ANNOTATED: &str = "user/-/state/com.google/annotated";
pub const STATE_READING_LIST: &str = "user/-/state/com.google/reading-list";
pub const STATE_ROOT: &str = "user/-/state/com.google/root";

/// An article identifier: 64 bits, written as signed decimal (short form) or as 16 zero-padded
/// hexadecimal digits behind [`LONG_ID_PREFIX`] (long form).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ArticleId(pub u64);

impl ArticleId {
    pub fn from_short(s: &str) -> Result<ArticleId> {
        s.trim().parse::<i64>().map(|n| ArticleId(n as u64)).map_err(|_| Error::Data(format!("bad short article id {s:?}")))
    }

    pub fn from_long(s: &str) -> Result<ArticleId> {
        let hex = s.strip_prefix(LONG_ID_PREFIX).ok_or_else(|| Error::Data(format!("bad long article id {s:?}")))?;
        if hex.len() != 16 {
            return Err(Error::Data(format!("bad long article id {s:?}")));
        }
        u64::from_str_radix(hex, 16).map(ArticleId).map_err(|_| Error::Data(format!("bad long article id {s:?}")))
    }

    /// Accepts either wire form.
    pub fn parse(s: &str) -> Result<ArticleId> {
        if s.starts_with(LONG_ID_PREFIX) {
            Self::from_long(s)
        } else {
            Self::from_short(s)
        }
    }

    pub fn to_short(self) -> String {
        (self.0 as i64).to_string()
    }

    pub fn to_long(self) -> String {
        format!("{LONG_ID_PREFIX}{:016x}", self.0)
    }

    /// Storage representation (SQLite integers are signed).
    pub fn to_db(self) -> i64 {
        self.0 as i64
    }

    pub fn from_db(n: i64) -> ArticleId {
        ArticleId(n as u64)
    }
}

impl fmt::Display for ArticleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_short())
    }
}

/// An Inoreader stream identifier such as `feed/https://example.org/rss` or
/// `user/-/label/Tech`. The user id is always normalized to `-`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StreamId(pub String);

impl StreamId {
    pub fn new(s: &str) -> StreamId {
        StreamId(normalize_user(s))
    }
    pub fn feed(url: &str) -> StreamId {
        StreamId(format!("feed/{url}"))
    }
    pub fn label(name: &str) -> StreamId {
        StreamId(format!("user/-/label/{name}"))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_feed(&self) -> bool {
        self.0.starts_with("feed/")
    }
    pub fn label_name(&self) -> Option<&str> {
        self.0.strip_prefix("user/-/label/")
    }
}

/// Replaces `user/<digits>/` with `user/-/`.
pub fn normalize_user(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("user/") {
        if let Some((id, tail)) = rest.split_once('/') {
            if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
                return format!("user/-/{tail}");
            }
        }
    }
    s.to_string()
}

/// A per-article state that can be set or cleared independently.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Membership {
    Read,
    Starred,
    /// Inoreader's Archive (undocumented stream); exclusive with Starred.
    Archived,
    /// A user tag, by bare name (no `user/-/label/` prefix).
    Label(String),
}

impl Membership {
    /// Stable key used in the database.
    pub fn key(&self) -> String {
        match self {
            Membership::Read => "read".into(),
            Membership::Starred => "starred".into(),
            Membership::Archived => "archived".into(),
            Membership::Label(n) => format!("label:{n}"),
        }
    }

    pub fn from_key(key: &str) -> Result<Membership> {
        Ok(match key {
            "read" => Membership::Read,
            "starred" => Membership::Starred,
            "archived" => Membership::Archived,
            k => match k.strip_prefix("label:") {
                Some(n) if !n.is_empty() => Membership::Label(n.to_string()),
                _ => return Err(Error::Data(format!("bad membership key {k:?}"))),
            },
        })
    }

    /// The tag string sent in `edit-tag` `a`/`r`.
    pub fn tag_id(&self) -> String {
        match self {
            Membership::Read => STATE_READ.into(),
            Membership::Starred => STATE_STARRED.into(),
            Membership::Archived => STATE_ARCHIVED.into(),
            Membership::Label(n) => format!("user/-/label/{n}"),
        }
    }

    /// Recognizes a category/tag string from an article object.
    pub fn from_tag_id(tag: &str) -> Option<Membership> {
        let t = normalize_user(tag);
        match t.as_str() {
            STATE_READ => Some(Membership::Read),
            STATE_STARRED => Some(Membership::Starred),
            STATE_ARCHIVED => Some(Membership::Archived),
            _ => t.strip_prefix("user/-/label/").map(|n| Membership::Label(n.to_string())),
        }
    }
}

/// What the user is looking at.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Collection {
    Starred,
    /// Inoreader's Archive.
    Archived,
    Unread,
    All,
    Feed(StreamId),
    Folder(String),
    Tag(String),
    SavedPages,
    Annotated,
    /// An Active Search (monitoring) stream.
    Monitoring(StreamId),
}

impl Collection {
    /// Stream id to enumerate on the server for this collection.
    pub fn stream_id(&self) -> StreamId {
        match self {
            Collection::Starred => StreamId::new(STATE_STARRED),
            Collection::Archived => StreamId::new(STATE_ARCHIVED),
            Collection::Unread | Collection::All => StreamId::new(STATE_READING_LIST),
            Collection::Feed(s) | Collection::Monitoring(s) => s.clone(),
            Collection::Folder(n) | Collection::Tag(n) => StreamId::label(n),
            Collection::SavedPages => StreamId::new(STATE_SAVED),
            Collection::Annotated => StreamId::new(STATE_ANNOTATED),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadState {
    NotDownloaded,
    /// Text is cached and readable; images not (all) present yet.
    TextReady,
    /// Text and every image are cached.
    Complete,
    /// Text is cached; some images permanently failed (retryable placeholders shown).
    MissingImages,
    Failed,
}

impl DownloadState {
    pub fn as_str(self) -> &'static str {
        match self {
            DownloadState::NotDownloaded => "not_downloaded",
            DownloadState::TextReady => "text_ready",
            DownloadState::Complete => "complete",
            DownloadState::MissingImages => "missing_images",
            DownloadState::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> DownloadState {
        match s {
            "text_ready" => DownloadState::TextReady,
            "complete" => DownloadState::Complete,
            "missing_images" => DownloadState::MissingImages,
            "failed" => DownloadState::Failed,
            _ => DownloadState::NotDownloaded,
        }
    }
    /// True when the article can be read without a network.
    pub fn readable_offline(self) -> bool {
        matches!(self, DownloadState::TextReady | DownloadState::Complete | DownloadState::MissingImages)
    }
}

/// A list row.
#[derive(Clone, Debug, PartialEq)]
pub struct ArticleSummary {
    pub id: ArticleId,
    pub title: String,
    pub source: String,
    pub published: i64,
    pub timestamp_usec: i64,
    pub read: bool,
    pub starred: bool,
    /// In Inoreader's Archive.
    pub archived: bool,
    pub download: DownloadState,
    pub words: u32,
    /// Unread and not seen on this device before the current visit (see ArticleQuery::visit_start_usec).
    pub new: bool,
    /// How far the article was read (0-100): the further of Inoreader's and this device's.
    pub progress: u8,
    /// Finished on Inoreader or on this device.
    pub finished: bool,
    /// What Inoreader says the item is; `None` when it reported no progress for it.
    pub kind: Option<SavedKind>,
    /// Length in seconds as Inoreader reports it (0 unknown).
    pub length_secs: u32,
    /// When it was saved to Read later, in seconds (0 unknown).
    pub saved_at: i64,
}

/// What a saved item is, as Inoreader classifies it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SavedKind {
    #[default]
    Article,
    Video,
    Podcast,
}

impl SavedKind {
    pub fn parse(s: &str) -> SavedKind {
        match s {
            "video" => SavedKind::Video,
            "podcast" => SavedKind::Podcast,
            _ => SavedKind::Article,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SavedKind::Article => "article",
            SavedKind::Video => "video",
            SavedKind::Podcast => "podcast",
        }
    }
}

/// Inoreader's reading progress for one saved item (undocumented `savedProgress`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedProgress {
    pub kind: SavedKind,
    pub length_secs: Option<u32>,
    pub percent: u8,
    pub finished: bool,
}

/// An article counts as finished at this percentage (Inoreader's threshold).
pub const FINISHED_PERCENT: u8 = 95;

/// Which saved articles Read later and the Archive show, by reading progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProgressFilter {
    #[default]
    All,
    /// No longer offered (Inoreader dropped it); stored choices map to All.
    NotStarted,
    InProgress,
    Finished,
    /// The Archive's "Unfinished".
    Unfinished,
}

impl ProgressFilter {
    /// Read later's status chips, as on Inoreader.
    pub const READ_LATER: [ProgressFilter; 3] = [ProgressFilter::All, ProgressFilter::InProgress, ProgressFilter::Finished];
    /// The Archive's status chips.
    pub const ARCHIVE: [ProgressFilter; 3] = [ProgressFilter::All, ProgressFilter::Finished, ProgressFilter::Unfinished];

    pub fn label(self) -> &'static str {
        match self {
            ProgressFilter::All => "All",
            ProgressFilter::NotStarted => "Not started",
            ProgressFilter::InProgress => "In progress",
            ProgressFilter::Finished => "Finished",
            ProgressFilter::Unfinished => "Unfinished",
        }
    }
}

/// Which kind of saved item Read later shows (Inoreader's Articles, Videos, Podcasts chips).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KindFilter {
    #[default]
    All,
    Articles,
    Videos,
    Podcasts,
}

impl KindFilter {
    pub const CHIPS: [KindFilter; 3] = [KindFilter::Articles, KindFilter::Videos, KindFilter::Podcasts];

    pub fn label(self) -> &'static str {
        match self {
            KindFilter::All => "All",
            KindFilter::Articles => "Articles",
            KindFilter::Videos => "Videos",
            KindFilter::Podcasts => "Podcasts",
        }
    }

    pub fn kind(self) -> Option<SavedKind> {
        match self {
            KindFilter::All => None,
            KindFilter::Articles => Some(SavedKind::Article),
            KindFilter::Videos => Some(SavedKind::Video),
            KindFilter::Podcasts => Some(SavedKind::Podcast),
        }
    }
}

impl ArticleSummary {
    /// The progress at the right of a saved row, as on Inoreader: "Resume (6 min left)" or "Finished"
    /// in Read later, "52% read" in the Archive (where finished items carry none).
    pub fn progress_text(&self) -> Option<String> {
        if self.starred {
            if self.finished {
                return Some("Finished".to_string());
            }
            if self.progress == 0 {
                return None;
            }
            return Some(match self.minutes_left() {
                Some(m) => format!("Resume ({} left)", crate::content::format_minutes(m)),
                None => format!("{}%", self.progress),
            });
        }
        if self.archived && !self.finished && self.progress > 0 {
            return Some(format!("{}% read", self.progress));
        }
        None
    }

    /// Seconds left to read (230 words a minute) or, for a timed video or podcast, to play;
    /// 0 when finished, -1 when the length is unknown. Matches the SQL of the "Least time left"
    /// sort exactly (integer arithmetic), which pages by it.
    pub fn seconds_left(&self) -> i64 {
        if self.finished {
            return 0;
        }
        let left = 100 - self.progress.min(100) as i64;
        let timed = matches!(self.kind, Some(SavedKind::Video | SavedKind::Podcast)) && self.length_secs > 0;
        if timed {
            self.length_secs as i64 * left / 100
        } else if self.words > 0 {
            self.words as i64 * 60 * left / (100 * 230)
        } else if self.length_secs > 0 {
            self.length_secs as i64 * left / 100
        } else {
            -1
        }
    }

    fn minutes_left(&self) -> Option<u32> {
        let left = 100 - self.progress.min(100) as u32;
        let from_secs = |s: u32| (s * left).div_ceil(100 * 60).max(1);
        let timed = matches!(self.kind, Some(SavedKind::Video | SavedKind::Podcast)) && self.length_secs > 0;
        if timed {
            Some(from_secs(self.length_secs))
        } else if self.words > 0 {
            Some((self.words * left).div_ceil(100 * 230).max(1))
        } else if self.length_secs > 0 {
            Some(from_secs(self.length_secs))
        } else {
            None
        }
    }

    /// "7 min read", or "19 min video" / "52 min listen" when Inoreader gives the duration.
    pub fn length_label(&self) -> Option<String> {
        if self.length_secs > 0 {
            let what = match self.kind {
                Some(SavedKind::Video) => Some("video"),
                Some(SavedKind::Podcast) => Some("listen"),
                _ => None,
            };
            if let Some(w) = what {
                return Some(format!("{} {w}", crate::content::format_minutes((self.length_secs / 60).max(1))));
            }
        }
        crate::content::format_read_time(self.words)
    }

    /// Publish time, or arrival time when the feed gave none. Matches the SQL ordering key.
    pub fn sort_time(&self) -> i64 {
        if self.published > 0 {
            self.published
        } else {
            self.timestamp_usec / 1_000_000
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArticleSort {
    #[default]
    Newest,
    Oldest,
    Shortest,
    Longest,
    Title,
    Source,
    /// Superseded by Newest in Read later (which orders by date saved); kept for stored choices.
    Saved,
    /// Saved lists only: furthest read first.
    Progress,
    /// Saved lists only: least reading (or listening) time left first.
    TimeLeft,
}

impl ArticleSort {
    /// The sorts of feeds, folders and tags.
    pub const FEEDS: [ArticleSort; 6] =
        [ArticleSort::Newest, ArticleSort::Oldest, ArticleSort::Shortest, ArticleSort::Longest, ArticleSort::Title, ArticleSort::Source];
    /// The sorts of Read later and the Archive, in Inoreader's order.
    pub const SAVED: [ArticleSort; 7] = [
        ArticleSort::Newest,
        ArticleSort::Oldest,
        ArticleSort::Source,
        ArticleSort::Longest,
        ArticleSort::Shortest,
        ArticleSort::Progress,
        ArticleSort::TimeLeft,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ArticleSort::Newest => "Newest first",
            ArticleSort::Oldest => "Oldest first",
            ArticleSort::Shortest => "Shortest first",
            ArticleSort::Longest => "Longest first",
            ArticleSort::Title => "Title (A to Z)",
            ArticleSort::Source => "Source (A to Z)",
            ArticleSort::Saved => "Newest first",
            ArticleSort::Progress => "Most progress first",
            ArticleSort::TimeLeft => "Least time left",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            ArticleSort::Newest | ArticleSort::Saved => "Newest",
            ArticleSort::Oldest => "Oldest",
            ArticleSort::Shortest => "Shortest",
            ArticleSort::Longest => "Longest",
            ArticleSort::Title => "Title",
            ArticleSort::Source => "Source",
            ArticleSort::Progress => "Progress",
            ArticleSort::TimeLeft => "Time left",
        }
    }
}

/// The order of folders (and tags) in the Categories tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CategorySort {
    /// Inoreader's own order (folders), tags A-Z.
    #[default]
    Inoreader,
    Name,
    MostUnread,
}

impl CategorySort {
    pub const ALL: [CategorySort; 3] = [CategorySort::Inoreader, CategorySort::Name, CategorySort::MostUnread];

    pub fn label(self) -> &'static str {
        match self {
            CategorySort::Inoreader => "Inoreader order",
            CategorySort::Name => "Name A\u{2013}Z",
            CategorySort::MostUnread => "Most unread first",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            CategorySort::Inoreader => "Inoreader order",
            CategorySort::Name => "A\u{2013}Z",
            CategorySort::MostUnread => "Most unread",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArticleGroup {
    #[default]
    None,
    /// New (unread and not seen before this visit) first.
    New,
    Unread,
    Source,
    /// Read later only: under Today, Yesterday, Earlier this week and the months (headers are
    /// made by the UI, which knows the clock).
    Date,
}

impl ArticleGroup {
    pub const FEEDS: [ArticleGroup; 4] = [ArticleGroup::None, ArticleGroup::New, ArticleGroup::Unread, ArticleGroup::Source];
    pub const READ_LATER: [ArticleGroup; 3] = [ArticleGroup::None, ArticleGroup::Source, ArticleGroup::Date];
    pub const ARCHIVE: [ArticleGroup; 2] = [ArticleGroup::None, ArticleGroup::Source];

    pub fn label(self) -> &'static str {
        match self {
            ArticleGroup::None => "No grouping",
            ArticleGroup::New => "New first",
            ArticleGroup::Unread => "Unread first",
            ArticleGroup::Source => "By feed",
            ArticleGroup::Date => "By date saved",
        }
    }

    /// The header an item falls under, if this grouping has headers.
    pub fn header(self, item: &ArticleSummary) -> Option<String> {
        match self {
            ArticleGroup::None | ArticleGroup::Date => None,
            ArticleGroup::New => Some(if item.new { "New" } else { "Earlier" }.to_string()),
            ArticleGroup::Unread => Some(if item.read { "Read" } else { "Unread" }.to_string()),
            ArticleGroup::Source => Some(if item.source.is_empty() { "Unknown source".to_string() } else { item.source.clone() }),
        }
    }
}

/// How one list is filtered, grouped (primary order) and sorted (secondary order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewOptions {
    /// Show only unread articles.
    #[serde(default)]
    pub unread_only: bool,
    pub group: ArticleGroup,
    pub sort: ArticleSort,
    /// Read later only: which saved articles to show by reading progress.
    #[serde(default)]
    pub progress: ProgressFilter,
    /// Read later only: which kind of item to show.
    #[serde(default)]
    pub kind: KindFilter,
}

impl ViewOptions {
    /// The defaults of each view: the Newsfeed is unread only, Read later (starred) shows
    /// everything, and folders, feeds and other streams show everything with unread first.
    pub fn default_for(c: &Collection) -> ViewOptions {
        match c {
            Collection::All | Collection::Unread => ViewOptions {
                unread_only: true,
                group: ArticleGroup::None,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All,
            },
            Collection::Starred => ViewOptions {
                unread_only: false,
                group: ArticleGroup::Date,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All,
            },
            Collection::Archived => ViewOptions {
                unread_only: false,
                group: ArticleGroup::None,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All,
            },
            _ => ViewOptions {
                unread_only: false,
                group: ArticleGroup::Unread,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All,
            },
        }
    }

    /// What is actually applied: no "unread first" when only unread is shown, and no source
    /// sort inside a source grouping. Read later and the Archive filter by progress instead of
    /// by unread; the kind filter and the date grouping belong to Read later alone.
    pub fn effective(self, c: &Collection) -> ViewOptions {
        let mut v = self;
        if matches!(c, Collection::Unread) {
            v.unread_only = true;
        }
        match c {
            Collection::Starred => {
                v.unread_only = false;
                if !ProgressFilter::READ_LATER.contains(&v.progress) {
                    v.progress = ProgressFilter::All;
                }
                if matches!(v.sort, ArticleSort::Saved | ArticleSort::Title) {
                    v.sort = ArticleSort::Newest;
                }
                if !ArticleGroup::READ_LATER.contains(&v.group) {
                    v.group = ArticleGroup::None;
                }
                if v.group == ArticleGroup::Date && !matches!(v.sort, ArticleSort::Newest | ArticleSort::Oldest) {
                    v.group = ArticleGroup::None;
                }
            }
            Collection::Archived => {
                v.unread_only = false;
                if !ProgressFilter::ARCHIVE.contains(&v.progress) {
                    v.progress = ProgressFilter::All;
                }
                if matches!(v.sort, ArticleSort::Saved | ArticleSort::Title) {
                    v.sort = ArticleSort::Newest;
                }
                if !ArticleGroup::ARCHIVE.contains(&v.group) {
                    v.group = ArticleGroup::None;
                }
                v.kind = KindFilter::All;
            }
            _ => {
                v.progress = ProgressFilter::All;
                v.kind = KindFilter::All;
                if matches!(v.sort, ArticleSort::Saved | ArticleSort::Progress | ArticleSort::TimeLeft) {
                    v.sort = ArticleSort::Newest;
                }
                if v.group == ArticleGroup::Date {
                    v.group = ArticleGroup::None;
                }
            }
        }
        if v.group == ArticleGroup::Unread && v.unread_only {
            v.group = ArticleGroup::None;
        }
        if v.group == ArticleGroup::Source && v.sort == ArticleSort::Source {
            v.sort = ArticleSort::Newest;
        }
        v
    }
}

/// Keyset position: the values of the last item shown, in every field an order can use.
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    pub read: bool,
    pub source: String,
    pub title: String,
    pub time: i64,
    pub words: u32,
    pub id: ArticleId,
    pub new: bool,
    pub saved_at: i64,
    pub progress: u8,
    pub finished: bool,
    /// Seconds left to read or listen; -1 unknown (see `ArticleSummary::seconds_left`).
    pub seconds_left: i64,
}

impl From<&ArticleSummary> for Cursor {
    fn from(a: &ArticleSummary) -> Cursor {
        Cursor {
            read: a.read,
            source: a.source.clone(),
            title: a.title.clone(),
            time: a.sort_time(),
            words: a.words,
            id: a.id,
            new: a.new,
            saved_at: a.saved_at,
            progress: a.progress,
            finished: a.finished,
            seconds_left: a.seconds_left(),
        }
    }
}

/// A link post from a discussion site: its extracted article and cached comments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscussionRow {
    pub site: String,
    pub ext_id: String,
    pub url: String,
    pub article_url: String,
    pub article_html: Option<String>,
    pub comment_count: u32,
    pub fetched: i64,
    pub comments_bytes: i64,
    pub pos_hash: String,
    pub pos_offset: u64,
    pub pos_anchor: String,
}

#[derive(Clone, Debug, Default)]
pub struct ArticleQuery {
    pub collection: Option<Collection>,
    pub unread_only: bool,
    /// Full-text query over downloaded articles.
    pub search: Option<String>,
    pub limit: usize,
    pub group: ArticleGroup,
    pub sort: ArticleSort,
    /// Keyset cursor: continue strictly after this item in the query's order.
    pub after: Option<Cursor>,
    /// Start of the current visit to the list: an unread article counts as new unless it was
    /// seen before this time. 0 makes every unread article new.
    pub visit_start_usec: i64,
    /// Saved lists only: filter by reading progress.
    pub progress: ProgressFilter,
    /// Read later only: filter by kind of item.
    pub kind: KindFilter,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArticlePage {
    pub items: Vec<ArticleSummary>,
    pub next: Option<Cursor>,
}

/// Position inside an article's published content version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingPosition {
    pub content_hash: String,
    /// Text byte offset from the HTML layout engine.
    pub offset: u64,
    /// Text-anchor excerpt used to relocate after a content version change.
    pub anchor: String,
    pub font_size: Option<f32>,
}

/// An explicit, immutable set of article ids a bulk action applies to.
#[derive(Clone, Debug, PartialEq)]
pub struct BulkSelection {
    pub id: i64,
    pub articles: Vec<ArticleId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkAction {
    MarkRead,
    MarkUnread,
    Star,
    Unstar,
    /// Move to Inoreader's Archive.
    Archive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoId(pub i64);

/// Result of persisting a local change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    pub generation: i64,
    /// False when the desired state equalled the known server state and nothing is pending.
    pub pending: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_forms_round_trip() {
        let id = ArticleId(0xffff_ffff_ffff_fffe);
        assert_eq!(id.to_short(), "-2");
        assert_eq!(id.to_long(), "tag:google.com,2005:reader/item/fffffffffffffffe");
        assert_eq!(ArticleId::parse("-2").unwrap(), id);
        assert_eq!(ArticleId::parse(&id.to_long()).unwrap(), id);
        assert_eq!(ArticleId::from_short("3614359203").unwrap().to_long(), "tag:google.com,2005:reader/item/00000000d76ebea3");
        assert!(ArticleId::from_long("tag:google.com,2005:reader/item/abc").is_err());
        assert_eq!(ArticleId::from_db(id.to_db()), id);
    }

    #[test]
    fn user_ids_are_normalized() {
        assert_eq!(StreamId::new("user/1005921515/label/MTB").0, "user/-/label/MTB");
        assert_eq!(Membership::from_tag_id("user/1005921515/state/com.google/starred"), Some(Membership::Starred));
        assert_eq!(Membership::from_key("label:a b").unwrap().tag_id(), "user/-/label/a b");
    }
}

#[cfg(test)]
mod view_option_tests {
    use super::*;

    #[test]
    fn defaults_per_view() {
        assert_eq!(
            ViewOptions::default_for(&Collection::All),
            ViewOptions {
                unread_only: true,
                group: ArticleGroup::None,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All
            }
        );
        assert_eq!(
            ViewOptions::default_for(&Collection::Starred),
            ViewOptions {
                unread_only: false,
                group: ArticleGroup::Date,
                sort: ArticleSort::Newest,
                progress: ProgressFilter::All,
                kind: KindFilter::All
            }
        );
        let folder = ViewOptions::default_for(&Collection::Folder("x".into()));
        assert_eq!((folder.unread_only, folder.group), (false, ArticleGroup::Unread));
        assert_eq!(ViewOptions::default_for(&Collection::Tag("t".into())).group, ArticleGroup::Unread);
    }

    #[test]
    fn effective_options_drop_redundant_choices() {
        let v = ViewOptions {
            unread_only: true,
            group: ArticleGroup::Unread,
            sort: ArticleSort::Newest,
            progress: ProgressFilter::All,
            kind: KindFilter::All,
        };
        assert_eq!(v.effective(&Collection::All).group, ArticleGroup::None);
        let all = ViewOptions { unread_only: false, ..v };
        assert_eq!(all.effective(&Collection::All).group, ArticleGroup::Unread);
        assert!(all.effective(&Collection::Unread).unread_only);
        let s = ViewOptions {
            unread_only: false,
            group: ArticleGroup::Source,
            sort: ArticleSort::Source,
            progress: ProgressFilter::All,
            kind: KindFilter::All,
        };
        assert_eq!(s.effective(&Collection::All).sort, ArticleSort::Newest);
    }

    #[test]
    fn effective_options_keep_saved_choices_to_the_saved_lists() {
        let v = ViewOptions {
            unread_only: true,
            group: ArticleGroup::Date,
            sort: ArticleSort::Progress,
            progress: ProgressFilter::InProgress,
            kind: KindFilter::Podcasts,
        };
        let e = v.effective(&Collection::Starred);
        assert_eq!(
            (e.unread_only, e.sort, e.progress, e.kind),
            (false, ArticleSort::Progress, ProgressFilter::InProgress, KindFilter::Podcasts)
        );
        assert_eq!(e.group, ArticleGroup::None, "the date grouping needs a date sort");
        let f = v.effective(&Collection::Folder("x".into()));
        assert_eq!((f.sort, f.progress, f.kind, f.group), (ArticleSort::Newest, ProgressFilter::All, KindFilter::All, ArticleGroup::None));
        let a = v.effective(&Collection::Archived);
        assert_eq!(
            (a.unread_only, a.sort, a.progress, a.kind, a.group),
            (false, ArticleSort::Progress, ProgressFilter::All, KindFilter::All, ArticleGroup::None)
        );
        // Choices the list no longer offers fall back.
        let old = ViewOptions { progress: ProgressFilter::NotStarted, sort: ArticleSort::Saved, ..v };
        let e = old.effective(&Collection::Starred);
        assert_eq!((e.progress, e.sort), (ProgressFilter::All, ArticleSort::Newest));
        let e = ViewOptions { progress: ProgressFilter::Unfinished, ..v }.effective(&Collection::Archived);
        assert_eq!(e.progress, ProgressFilter::Unfinished);
        let e = ViewOptions { progress: ProgressFilter::Unfinished, ..v }.effective(&Collection::Starred);
        assert_eq!(e.progress, ProgressFilter::All);
        assert_eq!(ViewOptions::default_for(&Collection::Archived).sort, ArticleSort::Newest);
    }

    #[test]
    fn date_group_needs_a_date_sort() {
        let v = ViewOptions { group: ArticleGroup::Date, sort: ArticleSort::Longest, ..ViewOptions::default_for(&Collection::Starred) };
        assert_eq!(v.effective(&Collection::Starred).group, ArticleGroup::None);
        let v = ViewOptions { sort: ArticleSort::Oldest, ..v };
        assert_eq!(v.effective(&Collection::Starred).group, ArticleGroup::Date);
    }

    #[test]
    fn progress_labels() {
        let mut a = ArticleSummary {
            id: ArticleId(1),
            title: String::new(),
            source: String::new(),
            published: 0,
            timestamp_usec: 0,
            read: false,
            starred: true,
            archived: false,
            download: DownloadState::NotDownloaded,
            words: 2300,
            new: false,
            progress: 40,
            finished: false,
            kind: Some(SavedKind::Article),
            length_secs: 0,
            saved_at: 0,
        };
        assert_eq!(a.progress_text().as_deref(), Some("Resume (6 min left)"));
        a.finished = true;
        assert_eq!(a.progress_text().as_deref(), Some("Finished"));
        a.finished = false;
        a.progress = 0;
        assert_eq!(a.progress_text(), None);
        a.progress = 40;
        a.starred = false;
        assert_eq!(a.progress_text(), None);
        let p = ArticleSummary { starred: true, words: 0, progress: 50, kind: Some(SavedKind::Podcast), length_secs: 3102, ..a.clone() };
        assert_eq!(p.progress_text().as_deref(), Some("Resume (26 min left)"));
        assert_eq!(p.length_label().as_deref(), Some("51 min listen"));
        let v = ArticleSummary { kind: Some(SavedKind::Video), length_secs: 1140, ..p };
        assert_eq!(v.length_label().as_deref(), Some("19 min video"));
        let archived = ArticleSummary { starred: false, archived: true, progress: 52, ..a.clone() };
        assert_eq!(archived.progress_text().as_deref(), Some("52% read"));
        assert_eq!(ArticleSummary { finished: true, ..archived }.progress_text(), None);
    }

    #[test]
    fn old_stored_options_still_parse() {
        let v: ViewOptions = serde_json::from_str(r#"{"group":"Unread","sort":"Newest"}"#).unwrap();
        assert!(!v.unread_only);
    }

    #[test]
    fn empty_source_has_a_header() {
        let a = ArticleSummary {
            id: ArticleId(1),
            title: String::new(),
            source: String::new(),
            published: 0,
            timestamp_usec: 0,
            read: false,
            starred: false,
            archived: false,
            download: DownloadState::NotDownloaded,
            words: 0,
            new: false,
            progress: 0,
            finished: false,
            kind: None,
            length_secs: 0,
            saved_at: 0,
        };
        assert_eq!(ArticleGroup::Source.header(&a).as_deref(), Some("Unknown source"));
        assert_eq!(ArticleGroup::New.header(&a).as_deref(), Some("Earlier"));
        assert_eq!(ArticleGroup::Unread.header(&a).as_deref(), Some("Unread"));
    }
}
