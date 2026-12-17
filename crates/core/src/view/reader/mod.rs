mod tool_bar;
mod bottom_bar;
mod results_bar;
mod margin_cropper;
mod chapter_label;
mod results_label;

use std::thread;
use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::path::PathBuf;
use std::io::prelude::*;
use std::fs::OpenOptions;
use std::collections::{VecDeque, BTreeMap};
use fxhash::{FxHashMap, FxHashSet};
use chrono::Local;
use regex::Regex;
use septem::prelude::*;
use septem::{Roman, Digit};
use rand_core::RngCore;
use crate::input::{DeviceEvent, FingerStatus, ButtonCode, ButtonStatus};
use crate::framebuffer::{Framebuffer, UpdateMode, Pixmap};
use crate::view::{View, Event, AppCmd, Hub, Bus, RenderQueue, RenderData};
use crate::view::{ViewId, Id, ID_FEEDER, EntryKind, EntryId, SliderId};
use crate::view::{SMALL_BAR_HEIGHT, BIG_BAR_HEIGHT, THICKNESS_MEDIUM};
use crate::unit::{scale_by_dpi, mm_to_px};
use crate::device::CURRENT_DEVICE;
use crate::helpers::AsciiExtension;
use crate::font::Fonts;
use crate::font::{family_search_path, reading_family_names};
use self::margin_cropper::{MarginCropper, BUTTON_DIAMETER};
use super::top_bar::TopBar;
use self::tool_bar::ToolBar;
use self::bottom_bar::BottomBar;
use self::results_bar::ResultsBar;
use crate::view::common::{locate, rlocate, locate_by_id};
use crate::view::common::{toggle_main_menu, toggle_battery_menu, toggle_clock_menu};
use crate::view::filler::Filler;
use crate::view::named_input::NamedInput;
use crate::view::search_bar::SearchBar;
use crate::view::keyboard::Keyboard;
use crate::view::menu::{Menu, MenuKind};
use crate::view::menu_entry::MenuEntry;
use crate::view::notification::show_notification;
use crate::view::inoink::article_bar::{ArticleBar, ArticleFooter, FooterStatus};
use crate::view::inoink::navigation_footer::footer_rect;
use crate::settings::{ButtonScheme, QueueTitles};
use crate::settings::{guess_frontlight, FinishedAction, SouthEastCornerAction, BottomRightGestureAction, SouthStripAction, WestStripAction, EastStripAction};
use crate::settings::{DEFAULT_TEXT_ALIGN, DEFAULT_LINE_HEIGHT, DEFAULT_MARGIN_WIDTH};
use crate::settings::{HYPHEN_PENALTY, STRETCH_TOLERANCE};
use crate::frontlight::LightLevels;
use crate::gesture::GestureEvent;
use crate::document::{Document, open, Location, TextLocation, BoundedText, Neighbors, BYTES_PER_PAGE};
use crate::document::{TocEntry, SimpleTocEntry, TocLocation, toc_as_html, annotations_as_html, bookmarks_as_html};
use crate::document::html::HtmlDocument;
use crate::metadata::{Info, FileInfo, ReaderInfo, Annotation, AnnotationSource, TextAlign, ZoomMode, ScrollMode, PageScheme};
use crate::metadata::{Margin, CroppingMargins, make_query};
use crate::metadata::{DEFAULT_CONTRAST_EXPONENT, DEFAULT_CONTRAST_GRAY};
use crate::geom::{Point, Vec2, Rectangle, Boundary, CornerSpec, BorderSpec};
use crate::geom::{Dir, DiagDir, CycleDir, LinearDir, Axis, Region, halves};
use crate::color::{BLACK, WHITE};
use crate::context::Context;
use inoink::model::{ArticleId, ReadingPosition};

const HISTORY_SIZE: usize = 32;
const RECT_DIST_JITTER: f32 = 24.0;
const MEM_SCHEME: &str = "mem:";

pub struct Reader {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    doc: Arc<Mutex<Box<dyn Document>>>,
    cache: BTreeMap<usize, Resource>,                // Cached page pixmaps.
    chunks: Vec<RenderChunk>,                        // Chunks of pages being rendered.
    text: FxHashMap<usize, Vec<BoundedText>>,        // Text of the current chunks.
    annotations: FxHashMap<usize, Vec<Annotation>>,  // Annotations for the current chunks.
    noninverted_regions: FxHashMap<usize, Vec<Boundary>>,
    focus: Option<ViewId>,
    search: Option<Search>,
    search_direction: LinearDir,
    held_buttons: FxHashSet<ButtonCode>,
    selection: Option<Selection>,
    target_annotation: Option<[TextLocation; 2]>,
    history: VecDeque<usize>,
    state: State,
    info: Info,
    current_page: usize,
    pages_count: usize,
    view_port: ViewPort,
    contrast: Contrast,
    synthetic: bool,
    page_turns: usize,
    reflowable: bool,
    ephemeral: bool,
    finished: bool,
    /// Set when this reader shows an InoInk article (positions go to the database).
    article: Option<ArticleBinding>,
    /// Set when this reader shows a linked page (its address); nothing about it is saved.
    web: Option<String>,
    web_content_bytes: usize,
    /// How far through an InoInk article the end of the shown page is (0 to 1).
    progress: f32,
    /// The article's page (0-based) and page count, when known.
    page_pos: Option<(usize, usize)>,
    last_checkpoint: std::time::Instant,
    last_saved_page: usize,
    /// Titles of the previous and next articles of the list (articles only).
    queue_titles: (Option<String>, Option<String>),
    footer_options: ReaderFooterOptions,
    /// When an article change was last requested, to ignore repeats while it opens.
    article_nav_at: Option<std::time::Instant>,
    /// The article's title, shown in the top margin of every page but the first (where the
    /// article's own heading is).
    running_header: Option<String>,
    /// Location of the first page.
    first_location: Option<usize>,
    /// Offsets of the comments page's thread anchors, for the running header.
    thread_starts: Vec<usize>,
    /// The other document (article or comments) this one was switched to from: Return goes back.
    doc_return: Option<crate::view::inoink::actions::DocKind>,
    /// "Return to page 3" while a jump can be undone (articles and comments only).
    return_label: Option<String>,
    /// An Aa panel slider being dragged: the page reflows as it moves.
    live_text: Option<LiveText>,
    /// Where text changes keep the reading position: the offset of the word that began the page
    /// when the changes started, and the page shown since (a page turn starts afresh).
    text_anchor: Option<(usize, usize)>,
    /// A Details page: the feed its source link opens.
    details_feed: Option<inoink::model::StreamId>,
    /// An article's first downloaded pictures, for its sleep cover.
    cover_sources: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct ReaderFooterOptions {
    enabled: bool,
    neighbor_titles: bool,
}

impl ReaderFooterOptions {
    fn content_rect(self, mut rect: Rectangle) -> Rectangle {
        if self.enabled {
            let dpi = CURRENT_DEVICE.dpi;
            let progress_height = scale_by_dpi(32.0, dpi) as i32;
            let titles_height = if self.neighbor_titles { scale_by_dpi(64.0, dpi) as i32 } else { 0 };
            rect.max.y = (rect.max.y - progress_height - titles_height).max(rect.min.y);
        }
        rect
    }
}

/// Live reflow while an Aa panel slider is dragged. Reflows are throttled: a value that arrives
/// while one is due waits for it, so layouts never queue up behind the finger.
#[derive(Debug)]
struct LiveText {
    /// The latest value not yet shown.
    pending: Option<(SliderId, f32)>,
    /// A `LiveTextTick` is on its way.
    tick_due: bool,
    /// When the last live reflow finished.
    last_reflow: Option<std::time::Instant>,
}

/// The least time between two live reflows, after the previous one is done.
const LIVE_REFLOW_GAP: std::time::Duration = std::time::Duration::from_millis(250);

/// How a text change shows on screen.
#[derive(Debug, Copy, Clone, PartialEq)]
enum Restyle {
    /// A tap: the usual page update, settings saved.
    Normal,
    /// During a drag: fast update, nothing saved, no prefetching.
    Live,
    /// The drag ended: a clean (full) refresh, settings saved.
    Release,
}

/// A change of the text (the fields set), applied in one layout.
#[derive(Debug, Clone, Default)]
struct TextChange {
    font_family: Option<String>,
    font_size: Option<f32>,
    line_height: Option<f32>,
    margin_width: Option<i32>,
    text_align: Option<TextAlign>,
}

impl TextChange {
    fn from_slider(id: SliderId, value: f32) -> TextChange {
        let value = crate::view::inoink::text_panel::snap(id, value);
        match id {
            SliderId::FontSize => TextChange { font_size: Some(value), ..Default::default() },
            SliderId::LineHeight => TextChange { line_height: Some(value), ..Default::default() },
            _ => TextChange { margin_width: Some(value as i32), ..Default::default() },
        }
    }
}

fn save_reader_settings(context: &Context) {
    let path = crate::settings::settings_path();
    if let Err(e) = crate::helpers::save_toml(&context.settings, path.as_path()) {
        eprintln!("Can't save settings: {:#}.", e);
    }
}

/// Sends a `LiveTextTick` once the gap since the last live reflow has passed, unless one is due.
fn schedule_live_tick(live: &mut LiveText, hub: &Hub) {
    if live.tick_due {
        return;
    }
    live.tick_due = true;
    let wait = live.last_reflow.map_or(std::time::Duration::ZERO, |t| LIVE_REFLOW_GAP.saturating_sub(t.elapsed()));
    if wait.is_zero() {
        // Behind the finger events already queued, so they coalesce.
        hub.send(Event::LiveTextTick).ok();
    } else {
        let hub = hub.clone();
        thread::spawn(move || {
            thread::sleep(wait);
            hub.send(Event::LiveTextTick).ok();
        });
    }
}

/// The page to show after a relayout, kept on the anchor word: `anchor` is the remembered word
/// and the page it was shown on, `current` the page shown now. Returns the anchor's offset.
fn anchor_offset(anchor: Option<(usize, usize)>, current: usize) -> usize {
    match anchor {
        Some((offset, page)) if page == current => offset,
        _ => current,
    }
}

/// The article a reader is showing.
#[derive(Debug, Clone)]
pub struct ArticleBinding {
    pub id: ArticleId,
    pub version: i64,
    pub content_hash: String,
    pub kind: crate::view::inoink::actions::DocKind,
}

#[derive(Debug)]
struct ViewPort {
    zoom_mode: ZoomMode,
    scroll_mode: ScrollMode,
    page_offset: Point,   // Offset relative to the top left corner of a resource's frame.
    margin_width: i32,
}

impl Default for ViewPort {
    fn default() -> Self {
        ViewPort {
            zoom_mode: ZoomMode::FitToPage,
            scroll_mode: ScrollMode::Screen,
            page_offset: pt!(0, 0),
            margin_width: 0,
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum State {
    Idle,
    Selection(i32),
    AdjustSelection,
}

#[derive(Debug)]
struct Selection {
    start: TextLocation,
    end: TextLocation,
    anchor: TextLocation,
}

#[derive(Debug)]
struct Resource {
    pixmap: Pixmap,
    frame: Rectangle,  // The pixmap's rectangle minus the cropping margins.
    scale: f32,
}

#[derive(Debug, Clone)]
struct RenderChunk {
    location: usize,
    frame: Rectangle,  // A subrectangle of the corresponding resource's frame.
    position: Point,
    scale: f32,
}

#[derive(Debug)]
struct Search {
    query: String,
    highlights: BTreeMap<usize, Vec<Vec<Boundary>>>,
    running: Arc<AtomicBool>,
    current_page: usize,
    results_count: usize,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            query: String::new(),
            highlights: BTreeMap::new(),
            running: Arc::new(AtomicBool::new(true)),
            current_page: 0,
            results_count: 0,
        }
    }
}

#[derive(Debug)]
struct Contrast {
    exponent: f32,
    gray: f32,
}

impl Default for Contrast {
    fn default() -> Contrast {
        Contrast {
            exponent: DEFAULT_CONTRAST_EXPONENT,
            gray: DEFAULT_CONTRAST_GRAY,
        }
    }
}

fn scaling_factor(rect: &Rectangle, cropping_margin: &Margin, screen_margin_width: i32, dims: (f32, f32), zoom_mode: ZoomMode) -> f32 {
    if let ZoomMode::Custom(sf) = zoom_mode {
        return sf;
    }

    let (page_width, page_height) = dims;
    let surface_width = (rect.width() as i32 - 2 * screen_margin_width) as f32;
    let frame_width = (1.0 - (cropping_margin.left + cropping_margin.right)) * page_width;
    let width_ratio = surface_width / frame_width;
    match zoom_mode {
        ZoomMode::FitToPage => {
            let surface_height = (rect.height() as i32 - 2 * screen_margin_width) as f32;
            let frame_height = (1.0 - (cropping_margin.top + cropping_margin.bottom)) * page_height;
            let height_ratio = surface_height / frame_height;
            width_ratio.min(height_ratio)
        },
        ZoomMode::FitToWidth => width_ratio,
        ZoomMode::Custom(_) => unreachable!(),
    }
}

fn build_pixmap(rect: &Rectangle, doc: &mut dyn Document, location: usize) -> (Pixmap, usize) {
    let scale = scaling_factor(rect, &Margin::default(), 0, doc.dims(location).unwrap(), ZoomMode::FitToPage);
    doc.pixmap(Location::Exact(location), scale, CURRENT_DEVICE.color_samples()).unwrap()
}

fn find_cut(frame: &Rectangle, y_pos: i32, scale: f32, dir: LinearDir, lines: &[BoundedText]) -> Option<i32> {
    let y_pos_u = y_pos as f32 / scale;
    let frame_u = frame.to_boundary() / scale;
    let mut rect_a: Option<Boundary> = None;
    let max_line_height = frame_u.height() / 10.0;

    for line in lines {
        if frame_u.contains(&line.rect) && line.rect.height() <= max_line_height &&
           y_pos_u >= line.rect.min.y && y_pos_u < line.rect.max.y {
            rect_a = Some(line.rect);
            break;
        }
    }

    rect_a.map(|ra| {
        if dir == LinearDir::Backward {
            (scale * ra.min.y).floor() as i32
        } else {
            (scale * ra.max.y).ceil() as i32
        }
    })
}

/// How new highlights look (Settings: the last style and colour chosen).
fn highlight_defaults(context: &Context) -> (inoink::highlight::HighlightStyle, inoink::highlight::HighlightColor) {
    crate::view::inoink::highlight_mark::defaults(&context.settings.inoink, CURRENT_DEVICE.color_samples() > 1)
}

fn word_separator(lang: &str) -> &'static str {
    let l = lang.to_ascii_lowercase();
    match l.as_str() {
        // https://en.wikipedia.org/wiki/Scriptio_continua
        // Japanese, Chinese, Burmese, Lao, Khmer, Thai, Bengali, Javanese, Sundanese.
        "ja" | "zh" | "my" | "lo" | "km" | "th" | "bn" | "jv" | "su" => "",
        _ => " ",
    }
}

/// Titles of the neighboring articles in the reading queue.
fn queue_titles(context: &Context, neighbors: (Option<ArticleId>, Option<ArticleId>)) -> (Option<String>, Option<String>) {
    let title = |n: ArticleId| {
        let t = context.inoink.store().and_then(|s| s.article_record(n).ok().flatten()).map(|r| r.title.trim().to_string()).unwrap_or_default();
        if t.is_empty() { "Untitled".to_string() } else { t }
    };
    (neighbors.0.map(title), neighbors.1.map(title))
}

impl Reader {
    fn content_rect(&self) -> Rectangle {
        self.footer_options.content_rect(self.rect)
    }

    fn article_bars_visible(&self) -> bool {
        locate::<ArticleBar>(self).is_some()
    }

    fn footer_rect_for(&self, rect: Rectangle) -> Rectangle {
        let content = self.footer_options.content_rect(rect);
        let row_height = if self.article_bars_visible() { footer_rect(rect, CURRENT_DEVICE.dpi).height() as i32 } else { 0 };
        rect![rect.min.x, (content.max.y - row_height).max(rect.min.y), rect.max.x, rect.max.y]
    }

    fn footer_rect(&self) -> Rectangle {
        self.footer_rect_for(self.rect)
    }

    fn interaction_content_rect(&self) -> Rectangle {
        let mut content = self.content_rect();
        if self.footer_options.enabled {
            content.max.y = content.max.y.min(self.footer_rect().min.y);
        }
        content
    }

    fn visible_bound(&self, chunk: &RenderChunk, bound: Boundary) -> Option<Rectangle> {
        let rect = (bound * chunk.scale).to_rect() - chunk.frame.min + chunk.position;
        let visible = chunk.frame - chunk.frame.min + chunk.position;
        rect.intersection(&visible)?.intersection(&self.interaction_content_rect())
    }

    pub fn new(rect: Rectangle, info: Info, hub: &Hub, context: &mut Context) -> Option<Reader> {
        let path = info.file.path.clone();
        let doc = open(&path)?;
        Reader::with_document(rect, info, doc, Some(hub), ReaderFooterOptions::default(), context)
    }

    /// Opens a cached InoInk article: the document root is the article's cache directory.
    pub fn new_article(rect: Rectangle, article: &crate::view::inoink::actions::OpenArticle, hub: &Hub, context: &mut Context) -> Option<Reader> {
        let mut doc = HtmlDocument::new(&article.path).map_err(|e| eprintln!("{}: {:#}.", article.path.display(), e)).ok()?;
        doc.set_viewer_stylesheet("css/inoink.css");
        // Room for the running header in the top margin, clear of the text.
        doc.set_top_reserve(scale_by_dpi(56.0, CURRENT_DEVICE.dpi) as i32);
        let mut info = Info {
            file: FileInfo { path: article.path.clone(), kind: "html".to_string(), size: 0 },
            .. Default::default()
        };
        info.reader = Some(ReaderInfo {
            current_page: article.offset.unwrap_or(0),
            .. Default::default()
        });
        let binding = ArticleBinding { id: article.id, version: article.version, content_hash: article.content_hash.clone(), kind: article.kind };
        let is_article = article.kind == crate::view::inoink::actions::DocKind::Article;
        let cover_sources = if is_article { doc.cover_image_sources() } else { Vec::new() };
        let neighbors = if is_article {
            context.inoink.queue.as_ref().map_or((None, None), |q| {
                (q.previous_before(article.id), q.next_after(article.id))
            })
        } else {
            (None, None)
        };
        let titles = queue_titles(context, neighbors);
        let footer = ReaderFooterOptions {
            enabled: true,
            neighbor_titles: context.settings.inoink.queue_titles == QueueTitles::Always
                && (titles.0.is_some() || titles.1.is_some()),
        };
        let mut reader = Reader::with_document(rect, info, Box::new(doc), Some(hub), footer, context)?;
        reader.article = Some(binding);
        reader.cover_sources = cover_sources;
        reader.queue_titles = titles;
        // Switched here from the article's other document: Return goes back to it.
        reader.doc_return = context.inoink.doc_return.take().filter(|(id, kind)| *id == article.id && *kind != article.kind).map(|(_, kind)| kind);
        for neighbor in [neighbors.0, neighbors.1].into_iter().flatten() {
            crate::view::inoink::actions::prefetch(context, neighbor);
        }
        reader.load_article_highlights(context);
        let mut rq = RenderQueue::new();
        if reader.is_article() {
            reader.running_header = Some(reader.article_title(context));
            reader.first_location = reader.doc.lock().unwrap().resolve_location(Location::Exact(0));
        }
        if article.kind == crate::view::inoink::actions::DocKind::Comments {
            // The top margin names the thread: find where each one starts, once.
            let (first, starts) = {
                let mut doc = reader.doc.lock().unwrap();
                let first = doc.resolve_location(Location::Exact(0));
                let mut starts = Vec::new();
                for n in 1..=2000 {
                    match doc.resolve_location(Location::LocalUri(0, format!("#inoink-t{n}"))) {
                        Some(o) => starts.push(o),
                        None => break,
                    }
                }
                (first, starts)
            };
            reader.first_location = first;
            reader.thread_starts = starts;
        }
        // Lay out the first page now so the first refresh shows the article, not a blank page.
        reader.update(Some(UpdateMode::Partial), hub, &mut rq, context);
        Some(reader)
    }

    /// Every word of the document with its location, in reading order.
    fn document_words(&mut self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = Vec::new();
        let mut doc = self.doc.lock().unwrap();
        let mut loc = doc.resolve_location(Location::Exact(0));
        let mut pages = 0usize;
        while let Some(o) = loc {
            if let Some((words, _)) = doc.words(Location::Exact(o)) {
                for w in words {
                    if let TextLocation::Dynamic(d) = w.location {
                        if out.last().map_or(true, |(_, last)| *last < d) {
                            out.push((w.text, d));
                        }
                    }
                }
            }
            pages += 1;
            match doc.resolve_location(Location::Next(o)) {
                Some(n) if n > o && pages < 100_000 => loc = Some(n),
                _ => break,
            }
        }
        out
    }

    /// Places this article's highlights (Inoreader's and the ones made on this device) in the
    /// text. One that cannot be found is left out (Details still lists it).
    fn load_article_highlights(&mut self, context: &mut Context) {
        let Some(binding) = self.article.clone() else { return };
        if binding.kind != crate::view::inoink::actions::DocKind::Article {
            return;
        }
        let Some(store) = context.inoink.store() else { return };
        let remote = store.remote_annotations(binding.id).unwrap_or_default();
        let local = store.highlights(binding.id).unwrap_or_default();
        if remote.is_empty() && local.is_empty() {
            return;
        }
        let summary = store.article_record(binding.id).ok().flatten().map(|r| r.summary_html).unwrap_or_default();
        let words = self.document_words();
        let refs: Vec<(&str, usize)> = words.iter().map(|(t, l)| (t.as_str(), *l)).collect();
        let mut found = Vec::new();
        for a in remote.iter().filter(|a| !a.text.trim().is_empty()) {
            let quote = inoink::highlight::quote_from_inoreader(&summary, a);
            if let Some((s, e)) = inoink::highlight::locate(&refs, &quote, None) {
                found.push(Annotation {
                    selection: [TextLocation::Dynamic(s), TextLocation::Dynamic(e)],
                    note: a.note.clone(),
                    text: quote.exact,
                    modified: chrono::DateTime::from_timestamp(a.added_on, 0).map(|d| d.naive_utc()).unwrap_or_default(),
                    source: AnnotationSource::Inoreader(a.id),
                    // Inoreader's annotations are underlined: they cannot be edited here.
                    style: inoink::highlight::HighlightStyle::Underline,
                    color: inoink::highlight::HighlightColor::Gray,
                });
            }
        }
        let mut anchored = Vec::new();
        for h in &local {
            let at = if h.content_hash == binding.content_hash {
                Some((h.start_loc as usize, h.end_loc as usize))
            } else {
                let at = inoink::highlight::locate(&refs, &h.quote, Some(h.start_loc as usize));
                if let Some((s, e)) = at {
                    anchored.push((h.uid.clone(), s as i64, e as i64));
                }
                at
            };
            if let Some((s, e)) = at {
                found.push(Annotation {
                    selection: [TextLocation::Dynamic(s), TextLocation::Dynamic(e)],
                    note: h.note.clone(),
                    text: h.quote.exact.clone(),
                    modified: chrono::DateTime::from_timestamp(h.modified, 0).map(|d| d.naive_utc()).unwrap_or_default(),
                    source: AnnotationSource::Local(h.uid.clone()),
                    style: h.style,
                    color: h.color,
                });
            }
        }
        if !anchored.is_empty() {
            if let Some(store) = context.inoink.store_mut() {
                for (uid, s, e) in &anchored {
                    let _ = store.set_highlight_anchor(uid, &binding.content_hash, *s, *e);
                }
            }
        }
        if let Some(r) = self.info.reader.as_mut() {
            r.annotations.extend(found);
        }
        self.update_annotations();
    }

    /// The text of the selection with its neighbouring words, for finding it again later.
    fn article_quote(&mut self, sel: [TextLocation; 2]) -> Option<inoink::highlight::TextQuote> {
        let exact = self.text_excerpt(sel)?;
        let words = self.document_words();
        let first = words.iter().position(|(_, l)| *l == sel[0].location())?;
        let last = words.iter().position(|(_, l)| *l == sel[1].location())?;
        let refs: Vec<&str> = words.iter().map(|(t, _)| t.as_str()).collect();
        let mut quote = inoink::highlight::quote_from_words(&refs, first, last);
        quote.exact = exact;
        Some(quote)
    }

    /// Saves a new highlight of an article in the database. Elsewhere (comments, linked pages)
    /// nothing is saved.
    fn persist_new_highlight(&mut self, sel: [TextLocation; 2], note: &str, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> AnnotationSource {
        let Some(binding) = self.article.clone().filter(|b| b.kind == crate::view::inoink::actions::DocKind::Article) else {
            return AnnotationSource::Plato;
        };
        let (style, color) = highlight_defaults(context);
        let saved = self.article_quote(sel).and_then(|quote| {
            let now = inoink::util::now_secs();
            let uid = inoink::highlight::new_uid();
            let h = inoink::highlight::Highlight {
                uid: uid.clone(),
                article: binding.id,
                quote,
                note: note.to_string(),
                content_hash: binding.content_hash.clone(),
                start_loc: sel[0].location() as i64,
                end_loc: sel[1].location() as i64,
                created: now,
                modified: now,
                deleted: false,
                style,
                color,
            };
            context.inoink.store_mut()?.insert_highlight(&h).ok().map(|_| uid)
        });
        match saved {
            Some(uid) => AnnotationSource::Local(uid),
            None => {
                self.notify("Could not save the highlight.", hub, rq, context);
                AnnotationSource::Plato
            }
        }
    }

    fn save_highlight_note(&self, uid: &str, note: &str, context: &mut Context) {
        let now = inoink::util::now_secs();
        if let Some(store) = context.inoink.store_mut() {
            let _ = store.set_highlight_note(uid, note, now);
        }
    }

    /// Opens the reading view of a linked page. Nothing about it is saved.
    pub fn new_web(rect: Rectangle, path: &std::path::Path, url: &str, hub: &Hub, context: &mut Context) -> Option<Reader> {
        let mut doc = HtmlDocument::new(path).map_err(|e| eprintln!("{}: {:#}.", path.display(), e)).ok()?;
        doc.set_viewer_stylesheet("css/inoink.css");
        let mut info = Info {
            file: FileInfo { path: path.to_path_buf(), kind: "html".to_string(), size: 0 },
            .. Default::default()
        };
        info.reader = Some(ReaderInfo { current_page: 0, .. Default::default() });
        let footer = ReaderFooterOptions { enabled: true, ..ReaderFooterOptions::default() };
        let mut reader = Reader::with_document(rect, info, Box::new(doc), Some(hub), footer, context)?;
        reader.web = Some(url.to_string());
        reader.refresh_footer(context);
        reader.web_content_bytes = std::fs::metadata(path).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
        reader.ephemeral = true;
        Some(reader)
    }

    /// Opens a public page with self-contained resources and no article binding or cache lease.
    pub fn new_web_content(rect: Rectangle, page: &inoink::web::PageDocument, _hub: &Hub, context: &mut Context) -> Option<Reader> {
        let bytes = page.assets.values().fold(page.html.len(), |total, bytes| total.saturating_add(bytes.len()));
        let mut doc = HtmlDocument::new_from_memory_with_assets(&page.html, Arc::clone(&page.assets));
        doc.set_viewer_stylesheet("css/inoink.css");
        let info = Info {
            file: FileInfo { path: PathBuf::from(MEM_SCHEME), kind: "html".to_string(), size: 0 },
            title: page.title.clone(),
            .. Default::default()
        };
        // The navigation helper paints the first page in the same event as the frame replacement.
        let footer = ReaderFooterOptions { enabled: true, ..ReaderFooterOptions::default() };
        let mut reader = Reader::with_document(rect, info, Box::new(doc), None, footer, context)?;
        {
            // HtmlDocument supplies a single marker page when layout produces nothing.
            // Do not replace an actionable frame with that blank page.
            let mut doc = reader.doc.lock().ok()?;
            let location = Location::Exact(reader.current_page);
            if doc.page_position(reader.current_page) == Some((0, 1))
                && doc.words(location.clone()).is_none_or(|(words, _)| words.is_empty())
                && doc.images(location).is_none_or(|(images, _)| images.is_empty())
            {
                return None;
            }
        }
        reader.web = Some(page.requested_url.clone());
        reader.refresh_footer(context);
        reader.web_content_bytes = bytes;
        reader.ephemeral = true;
        Some(reader)
    }

    /// Source HTML and asset bytes retained by this temporary reader.
    pub fn web_content_bytes(&self) -> Option<usize> {
        self.web.as_ref().map(|_| self.web_content_bytes)
    }

    fn with_document(rect: Rectangle, mut info: Info, doc: Box<dyn Document>, hub: Option<&Hub>, footer_options: ReaderFooterOptions, context: &mut Context) -> Option<Reader> {
        let id = ID_FEEDER.next();
        let settings = &context.settings;

        Some(doc).and_then(|mut doc| {
            let content = footer_options.content_rect(rect);
            let (width, height) = (content.width(), content.height());
            let font_size = info.reader.as_ref().and_then(|r| r.font_size)
                                .unwrap_or(settings.reader.font_size);

            doc.layout(width, height, font_size, CURRENT_DEVICE.dpi);

            let margin_width = info.reader.as_ref().and_then(|r| r.margin_width)
                                   .unwrap_or(settings.reader.margin_width);

            if margin_width != DEFAULT_MARGIN_WIDTH {
                doc.set_margin_width(margin_width);
            }

            let font_family = info.reader.as_ref().and_then(|r| r.font_family.as_ref())
                                  .unwrap_or(&settings.reader.font_family);

            if font_family != crate::font::BUILTIN_FONT_FAMILY {
                doc.set_font_family(font_family, family_search_path(font_family, &settings.reader.font_path));
            }

            let line_height = info.reader.as_ref().and_then(|r| r.line_height)
                                  .unwrap_or(settings.reader.line_height);

            if (line_height - DEFAULT_LINE_HEIGHT).abs() > f32::EPSILON {
                doc.set_line_height(line_height);
            }

            let text_align = info.reader.as_ref().and_then(|r| r.text_align)
                                 .unwrap_or(settings.reader.text_align);

            if text_align != DEFAULT_TEXT_ALIGN {
                doc.set_text_align(text_align);
            }

            let hyphen_penalty = settings.reader.paragraph_breaker.hyphen_penalty;

            if hyphen_penalty != HYPHEN_PENALTY {
                doc.set_hyphen_penalty(hyphen_penalty);
            }

            let stretch_tolerance = settings.reader.paragraph_breaker.stretch_tolerance;

            if stretch_tolerance != STRETCH_TOLERANCE {
                doc.set_stretch_tolerance(stretch_tolerance);
            }

            if settings.reader.ignore_document_css {
                doc.set_ignore_document_css(true);
            }

            let first_location = doc.resolve_location(Location::Exact(0))?;

            let mut view_port = ViewPort::default();
            let mut contrast = Contrast::default();
            let pages_count = doc.pages_count();
            let current_page;

            // TODO: use get_or_insert_with?
            if let Some(ref mut r) = info.reader {
                r.opened = Local::now().naive_local();

                if r.finished {
                    r.finished = false;
                    r.current_page = first_location;
                    r.page_offset = None;
                }

                current_page = doc.resolve_location(Location::Exact(r.current_page))
                                  .unwrap_or(first_location);

                if let Some(zoom_mode) = r.zoom_mode {
                    view_port.zoom_mode = zoom_mode;
                }

                if let Some(scroll_mode) = r.scroll_mode {
                    view_port.scroll_mode = scroll_mode;
                } else {
                    view_port.scroll_mode = if settings.reader.continuous_fit_to_width {
                        ScrollMode::Screen
                    } else {
                        ScrollMode::Page
                    };
                }

                if let Some(page_offset) = r.page_offset {
                    view_port.page_offset = page_offset;
                }

                if !doc.is_reflowable() {
                    view_port.margin_width = mm_to_px(r.screen_margin_width.unwrap_or(0) as f32,
                                                      CURRENT_DEVICE.dpi) as i32;
                }

                if let Some(exponent) = r.contrast_exponent {
                    contrast.exponent = exponent;
                }

                if let Some(gray) = r.contrast_gray {
                    contrast.gray = gray;
                }
            } else {
                current_page = first_location;

                info.reader = Some(ReaderInfo {
                    current_page,
                    pages_count,
                    .. Default::default()
                });
            }

            let synthetic = doc.has_synthetic_page_numbers();
            let reflowable = doc.is_reflowable();

            println!("{}", info.file.path.display());

            if let Some(hub) = hub {
                hub.send(Event::Update(UpdateMode::Partial)).ok();
            }

            Some(Reader {
                id,
                rect,
                children: Vec::new(),
                doc: Arc::new(Mutex::new(doc)),
                cache: BTreeMap::new(),
                chunks: Vec::new(),
                text: FxHashMap::default(),
                annotations: FxHashMap::default(),
                noninverted_regions: FxHashMap::default(),
                focus: None,
                search: None,
                search_direction: LinearDir::Forward,
                held_buttons: FxHashSet::default(),
                selection: None,
                target_annotation: None,
                history: VecDeque::new(),
                state: State::Idle,
                info,
                current_page,
                pages_count,
                view_port,
                synthetic,
                page_turns: 0,
                contrast,
                ephemeral: false,
                reflowable,
                finished: false,
                article: None,
                web: None,
                web_content_bytes: 0,
                progress: 0.0,
                page_pos: None,
                last_checkpoint: std::time::Instant::now(),
                last_saved_page: 0,
                queue_titles: (None, None),
                footer_options,
                article_nav_at: None,
                running_header: None,
                first_location: None,
                thread_starts: Vec::new(),
                doc_return: None,
                return_label: None,
                live_text: None,
                text_anchor: None,
                details_feed: None,
                cover_sources: Vec::new(),
            })
        })
    }

    pub fn from_html(rect: Rectangle, html: &str, link_uri: Option<&str>, hub: &Hub, context: &mut Context) -> Reader {
        let id = ID_FEEDER.next();

        let mut info = Info {
            file: FileInfo {
                path: PathBuf::from(MEM_SCHEME),
                kind: "html".to_string(),
                size: html.len() as u64,
            },
            .. Default::default()
        };

        let mut doc = HtmlDocument::new_from_memory(html);
        let (width, height) = (rect.width(), rect.height());
        let font_size = context.settings.reader.font_size;
        doc.layout(width, height, font_size, CURRENT_DEVICE.dpi);
        let pages_count = doc.pages_count();
        info.title = doc.title().unwrap_or_default();

        let mut current_page = 0;
        if let Some(link_uri) = link_uri {
            let mut loc = Location::Exact(0);
            while let Some((links, offset)) = doc.links(loc) {
                if links.iter().any(|link| link.text == link_uri) {
                    current_page = offset;
                    break;
                }
                loc = Location::Next(offset);
            }
        }

        hub.send(Event::Update(UpdateMode::Partial)).ok();

        Reader {
            id,
            rect,
            children: Vec::new(),
            doc: Arc::new(Mutex::new(Box::new(doc))),
            cache: BTreeMap::new(),
            chunks: Vec::new(),
            text: FxHashMap::default(),
            annotations: FxHashMap::default(),
            noninverted_regions: FxHashMap::default(),
            focus: None,
            search: None,
            search_direction: LinearDir::Forward,
            held_buttons: FxHashSet::default(),
            selection: None,
            target_annotation: None,
            history: VecDeque::new(),
            state: State::Idle,
            info,
            current_page,
            pages_count,
            view_port: ViewPort::default(),
            synthetic: true,
            page_turns: 0,
            contrast: Contrast::default(),
            ephemeral: true,
            reflowable: true,
            finished: false,
            article: None,
            web: None,
            web_content_bytes: 0,
            progress: 0.0,
            page_pos: None,
            last_checkpoint: std::time::Instant::now(),
            last_saved_page: 0,
            queue_titles: (None, None),
            footer_options: ReaderFooterOptions::default(),
            article_nav_at: None,
            running_header: None,
            first_location: None,
            thread_starts: Vec::new(),
            doc_return: None,
            return_label: None,
            live_text: None,
            text_anchor: None,
            details_feed: None,
            cover_sources: Vec::new(),
        }
    }

    /// An article's Details page. Its source links to the article's feed.
    pub fn from_details(rect: Rectangle, id: ArticleId, hub: &Hub, context: &mut Context) -> Option<Reader> {
        let (html, feed) = {
            let store = context.inoink.store()?;
            let rec = store.article_record(id).ok().flatten()?;
            (crate::view::inoink::details::details_html(store, id, &rec), rec.feed_stream())
        };
        let mut reader = Reader::from_html(rect, &html, None, hub, context);
        reader.details_feed = feed;
        Some(reader)
    }

    fn load_pixmap(&mut self, location: usize) {
        if self.cache.contains_key(&location) {
            return;
        }

        let mut doc = self.doc.lock().unwrap();
        let cropping_margin = self.info.reader.as_ref()
                                  .and_then(|r| r.cropping_margins.as_ref()
                                                 .map(|c| c.margin(location)))
                                  .cloned().unwrap_or_default();
        let dims = doc.dims(location).unwrap_or((3.0, 4.0));
        let screen_margin_width = self.view_port.margin_width;
        let scale = scaling_factor(&self.content_rect(), &cropping_margin, screen_margin_width, dims, self.view_port.zoom_mode);
        if let Some((pixmap, _)) = doc.pixmap(Location::Exact(location), scale, CURRENT_DEVICE.color_samples()) {
            let frame = rect![(cropping_margin.left * pixmap.width as f32).ceil() as i32,
                              (cropping_margin.top * pixmap.height as f32).ceil() as i32,
                              ((1.0 - cropping_margin.right) * pixmap.width as f32).floor() as i32,
                              ((1.0 - cropping_margin.bottom) * pixmap.height as f32).floor() as i32];
            self.cache.insert(location, Resource { pixmap, frame, scale });
        } else {
            let width = (dims.0 as f32 * scale).max(1.0) as u32;
            let height = (dims.1 as f32 * scale).max(1.0) as u32;
            let pixmap = Pixmap::empty(width, height, CURRENT_DEVICE.color_samples());
            let frame = pixmap.rect();
            self.cache.insert(location, Resource { pixmap, frame, scale });
        }
    }

    fn load_text(&mut self, location: usize) {
        if self.text.contains_key(&location) {
            return;
        }

        let mut doc = self.doc.lock().unwrap();
        let loc = Location::Exact(location);
        let words = doc.words(loc)
                       .map(|(words, _)| words)
                       .unwrap_or_default();
        self.text.insert(location, words);
    }

    fn go_to_page(&mut self, location: usize, record: bool, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let loc = {
            let mut doc = self.doc.lock().unwrap();
            doc.resolve_location(Location::Exact(location))
        };

        if let Some(location) = loc {
            if record {
                self.history.push_back(self.current_page);
                if self.history.len() > HISTORY_SIZE {
                    self.history.pop_front();
                }
            }

            if let Some(ref mut s) = self.search {
                s.current_page = s.highlights.range(..=location).count().saturating_sub(1);
            }

            self.current_page = location;
            self.view_port.page_offset = pt!(0);
            self.selection = None;
            self.state = State::Idle;
            self.update(None, hub, rq, context);
            self.update_bottom_bar(rq);

            if self.search.is_some() {
                self.update_results_bar(rq);
            }
        }
    }

    fn go_to_chapter(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let current_page = self.current_page;
        let loc = {
            let mut doc = self.doc.lock().unwrap();
            if let Some(toc) = self.toc()
                                   .or_else(|| doc.toc()) {
                let chap_offset = if dir == CycleDir::Previous {
                   doc.chapter(current_page, &toc)
                      .and_then(|(chap, _)| doc.resolve_location(chap.location.clone()))
                      .and_then(|chap_offset| if chap_offset < current_page { Some(chap_offset) } else { None })
                } else {
                    None
                };
                chap_offset.or_else(||
                    doc.chapter_relative(current_page, dir, &toc)
                       .and_then(|rel_chap| doc.resolve_location(rel_chap.location.clone())))
            } else {
                None
            }
        };
        if let Some(location) = loc {
            self.go_to_page(location, true, hub, rq, context);
        }
    }

    fn text_location_range(&self) -> Option<[TextLocation; 2]> {
        let mut min_loc = None;
        let mut max_loc = None;
        for chunk in &self.chunks {
            for word in &self.text[&chunk.location] {
                let rect = (word.rect * chunk.scale).to_rect();
                if rect.overlaps(&chunk.frame) {
                    if let Some(ref mut min) = min_loc {
                        if word.location < *min {
                            *min = word.location;
                        }
                    } else {
                        min_loc = Some(word.location);
                    }
                    if let Some(ref mut max) = max_loc {
                        if word.location > *max {
                            *max = word.location;
                        }
                    } else {
                        max_loc = Some(word.location);
                    }
                }
            }
        }

        min_loc.and_then(|min| max_loc.map(|max| [min, max]))
    }

    fn go_to_bookmark(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let loc_bkm = self.info.reader.as_ref().and_then(|r| {
            match dir {
                CycleDir::Next => r.bookmarks.range(self.current_page+1 ..)
                                   .next().cloned(),
                CycleDir::Previous => r.bookmarks.range(.. self.current_page)
                                       .next_back().cloned(),
            }
        });

        if let Some(location) = loc_bkm {
            self.go_to_page(location, true, hub, rq, context);
        }
    }

    fn go_to_annotation(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let loc_annot = self.info.reader.as_ref().and_then(|r| {
            match dir {
                CycleDir::Next => self.text_location_range().and_then(|[_, max]| {
                    r.annotations.iter()
                     .filter(|annot| annot.selection[0] > max)
                     .map(|annot| annot.selection[0]).min()
                     .map(|tl| tl.location())
                }),
                CycleDir::Previous => self.text_location_range().and_then(|[min, _]| {
                    r.annotations.iter()
                     .filter(|annot| annot.selection[1] < min)
                     .map(|annot| annot.selection[1]).max()
                     .map(|tl| tl.location())
                }),
            }
        });

        if let Some(location) = loc_annot {
            self.go_to_page(location, true, hub, rq, context);
        }
    }

    fn go_to_last_page(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        if let Some(location) = self.history.pop_back() {
            self.go_to_page(location, false, hub, rq, context);
        }
    }

    fn vertical_scroll(&mut self, delta_y: i32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if delta_y == 0 || self.view_port.zoom_mode == ZoomMode::FitToPage || self.cache.is_empty() {
            return;
        }

        let mut next_top_offset = self.view_port.page_offset.y + delta_y;
        let mut location = self.current_page;

        match self.view_port.scroll_mode {
            ScrollMode::Screen => {
                let max_top_offset = self.cache[&location].frame.height().saturating_sub(1) as i32;

                if next_top_offset < 0 {
                    let mut doc = self.doc.lock().unwrap();
                    if let Some(previous_location) = doc.resolve_location(Location::Previous(location)) {
                        if !self.cache.contains_key(&previous_location) {
                            return;
                        }
                        location = previous_location;
                        let frame = self.cache[&location].frame;
                        next_top_offset = (frame.height() as i32 + next_top_offset).max(0);
                    } else {
                        next_top_offset = 0;
                    }
                } else if next_top_offset > max_top_offset {
                    let mut doc = self.doc.lock().unwrap();
                    if let Some(next_location) = doc.resolve_location(Location::Next(location)) {
                        if !self.cache.contains_key(&next_location) {
                            return;
                        }
                        location = next_location;
                        let frame = self.cache[&location].frame;
                        let mto = frame.height().saturating_sub(1) as i32;
                        next_top_offset = (next_top_offset - max_top_offset - 1).min(mto);
                    } else {
                        next_top_offset = max_top_offset;
                    }
                }

                {
                    let Resource { frame, scale, .. } = *self.cache.get(&location).unwrap();
                    let mut doc = self.doc.lock().unwrap();
                    if let Some((lines, _)) = doc.lines(Location::Exact(location)) {
                        if let Some(mut y_pos) = find_cut(&frame, frame.min.y + next_top_offset,
                                                          scale, LinearDir::Forward, &lines) {
                            y_pos = y_pos.clamp(frame.min.y, frame.max.y - 1);
                            next_top_offset = y_pos - frame.min.y;
                        }
                    }
                }
            },
            ScrollMode::Page => {
                let frame_height = self.cache[&location].frame.height() as i32;
                let available_height = self.content_rect().height() as i32 - 2 * self.view_port.margin_width;
                if frame_height > available_height {
                    next_top_offset = next_top_offset.max(0).min(frame_height - available_height);
                } else {
                    next_top_offset = self.view_port.page_offset.y;
                }
            },
        }

        let location_changed = location != self.current_page;
        if !location_changed && next_top_offset == self.view_port.page_offset.y {
            return;
        }

        self.view_port.page_offset.y = next_top_offset;
        self.current_page = location;
        self.update(None, hub, rq, context);

        if location_changed {
            if let Some(ref mut s) = self.search {
                s.current_page = s.highlights.range(..=location).count().saturating_sub(1);
            }
            self.update_bottom_bar(rq);
            if self.search.is_some() {
                self.update_results_bar(rq);
            }
        }
    }

    fn directional_scroll(&mut self, delta: Point, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if delta == pt!(0) || self.cache.is_empty() {
            return;
        }

        let Resource { frame, .. } = self.cache[&self.current_page];
        let next_page_offset = self.view_port.page_offset + delta;
        let vpw = self.rect.width() as i32 - 2 * self.view_port.margin_width;
        let vph = self.content_rect().height() as i32 - 2 * self.view_port.margin_width;
        let vprect = rect![pt!(0), pt!(vpw, vph)] + next_page_offset + frame.min;

        if vprect.overlaps(&frame) {
            self.view_port.page_offset = next_page_offset;
            self.update(None, hub, rq, context);
        }
    }

    fn go_to_neighbor(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if self.chunks.is_empty() {
            return;
        }

        let current_page = self.current_page;
        let page_offset = self.view_port.page_offset;

        let loc = {
            let neighloc = match dir { 
                CycleDir::Previous => {
                    match self.view_port.zoom_mode {
                        ZoomMode::FitToPage => Location::Previous(current_page),
                        ZoomMode::FitToWidth => match self.view_port.scroll_mode {
                            ScrollMode::Screen => {
                                let first_chunk = self.chunks.first().cloned().unwrap();
                                let mut location = first_chunk.location;
                                let available_height = self.content_rect().height() as i32 - 2 * self.view_port.margin_width;
                                let mut height = 0;

                                loop {
                                    self.load_pixmap(location);
                                    self.load_text(location);
                                    let Resource { mut frame, .. } = self.cache[&location];
                                    if location == first_chunk.location {
                                        frame.max.y = first_chunk.frame.min.y;
                                    }
                                    height += frame.height() as i32;
                                    if height >= available_height {
                                        break;
                                    }
                                    let mut doc = self.doc.lock().unwrap();
                                    if let Some(previous_location) = doc.resolve_location(Location::Previous(location)) {
                                        location = previous_location;
                                    } else {
                                        break;
                                    }
                                }

                                let mut next_top_offset = (height - available_height).max(0);
                                if height > available_height {
                                    let Resource { frame, scale, .. } = self.cache[&location];
                                    let mut doc = self.doc.lock().unwrap();
                                    if let Some((lines, _)) = doc.lines(Location::Exact(location)) {
                                        if let Some(mut y_pos) = find_cut(&frame, frame.min.y + next_top_offset,
                                            scale, LinearDir::Forward, &lines) {
                                            y_pos = y_pos.clamp(frame.min.y, frame.max.y - 1);
                                            next_top_offset = y_pos - frame.min.y;
                                        }
                                    }
                                }

                                self.view_port.page_offset.y = next_top_offset;
                                Location::Exact(location)
                            },
                            ScrollMode::Page => {
                                let available_height = self.content_rect().height() as i32 - 2 * self.view_port.margin_width;
                                if self.view_port.page_offset.y > 0 {
                                    self.view_port.page_offset.y = (self.view_port.page_offset.y - available_height).max(0);
                                    Location::Exact(current_page)
                                } else {
                                    let previous_location = self.doc.lock().unwrap()
                                                                .resolve_location(Location::Previous(current_page));
                                    if let Some(location) = previous_location {
                                        self.load_pixmap(location);
                                        let frame = self.cache[&location].frame;
                                        self.view_port.page_offset.y = (frame.height() as i32 - available_height).max(0);
                                    }
                                    Location::Previous(current_page)
                                }
                            },
                        },
                        ZoomMode::Custom(_) => {
                            self.view_port.page_offset = pt!(0);
                            Location::Previous(current_page)
                        },
                    }
                },
                CycleDir::Next => {
                    match self.view_port.zoom_mode {
                        ZoomMode::FitToPage => Location::Next(current_page),
                        ZoomMode::FitToWidth => match self.view_port.scroll_mode {
                            ScrollMode::Screen => {
                                let &RenderChunk { location, frame, .. } = self.chunks.last().unwrap();
                                self.load_pixmap(location);
                                self.load_text(location);
                                let pixmap_frame = self.cache[&location].frame;
                                let next_top_offset = frame.max.y - pixmap_frame.min.y;
                                if next_top_offset == pixmap_frame.height() as i32 {
                                    self.view_port.page_offset.y = 0;
                                    Location::Next(location)
                                } else {
                                    self.view_port.page_offset.y = next_top_offset;
                                    Location::Exact(location)
                                }
                            },
                            ScrollMode::Page => {
                                let available_height = self.content_rect().height() as i32 - 2 * self.view_port.margin_width;
                                let frame_height = self.cache[&current_page].frame.height() as i32;
                                let next_top_offset = self.view_port.page_offset.y + available_height;
                                if frame_height < available_height || next_top_offset == frame_height {
                                    self.view_port.page_offset.y = 0;
                                    Location::Next(current_page)
                                } else {
                                    self.view_port.page_offset.y = next_top_offset.min(frame_height - available_height);
                                    Location::Exact(current_page)
                                }
                            },
                        },
                        ZoomMode::Custom(_) => {
                            self.view_port.page_offset = pt!(0);
                            Location::Next(current_page)
                        },
                    }
                },
            };
            let mut doc = self.doc.lock().unwrap();
            doc.resolve_location(neighloc)
        };
        match loc {
            Some(location) if location != current_page || self.view_port.page_offset != page_offset => {
                if let Some(ref mut s) = self.search {
                    s.current_page = s.highlights.range(..=location).count().saturating_sub(1);
                }

                self.current_page = location;
                self.selection = None;
                self.state = State::Idle;
                self.update(None, hub, rq, context);
                self.update_bottom_bar(rq);

                if self.search.is_some() {
                    self.update_results_bar(rq);
                }
            },
            _ => {
                match dir {
                    _ if self.article.as_ref().map(|a| a.kind) == Some(crate::view::inoink::actions::DocKind::Comments) => {},
                    CycleDir::Next if self.article.is_some() => {
                        self.finished = true;
                        self.show_article_end(rq, context);
                    },
                    CycleDir::Next => {
                        self.finished = true;
                        let action = if self.ephemeral {
                            FinishedAction::Notify
                        } else {
                            context.settings.reader.finished
                        };
                        match action {
                            FinishedAction::Notify => {
                                show_notification(self, "No next page.".to_string(),
                                                              hub, rq, context);
                            },
                            FinishedAction::Close => {
                                self.quit(context);
                                hub.send(Event::Back).ok();
                            },
                        }
                    },
                    CycleDir::Previous if self.article.is_some() => {
                        // Before the first page: the last page of the previous article in the list.
                        let id = self.article.as_ref().map(|a| a.id);
                        let prev = id.and_then(|id| context.inoink.queue.as_ref().and_then(|q| q.previous_before(id)));
                        if let Some(prev) = prev {
                            if !self.nav_blocked(hub, rq, context) {
                                self.article_nav_at = Some(std::time::Instant::now());
                                context.inoink.open_at_end = true;
                                hub.send(Event::OpenNext(prev)).ok();
                            }
                        }
                    },
                    CycleDir::Previous => {
                        show_notification(self, "No previous page.".to_string(),
                                                      hub, rq, context);
                    },
                }
            },
        }
    }

    fn go_to_results_page(&mut self, index: usize, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let mut loc = None;
        if let Some(ref mut s) = self.search {
            if index < s.highlights.len() {
                s.current_page = index;
                loc = Some(*s.highlights.keys().nth(index).unwrap());
            }
        }
        if let Some(location) = loc {
            self.current_page = location;
            self.view_port.page_offset = pt!(0, 0);
            self.selection = None;
            self.state = State::Idle;
            self.update_results_bar(rq);
            self.update_bottom_bar(rq);
            self.update(None, hub, rq, context);
        }
    }

    fn go_to_results_neighbor(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        let loc = self.search.as_ref().and_then(|s| {
            match dir {
                CycleDir::Next => s.highlights.range(self.current_page+1..)
                                              .next().map(|e| *e.0),
                CycleDir::Previous => s.highlights.range(..self.current_page)
                                                  .next_back().map(|e| *e.0),
            }
        });
        if let Some(location) = loc {
            if let Some(ref mut s) = self.search {
                s.current_page = s.highlights.range(..=location).count().saturating_sub(1);
            }
            self.view_port.page_offset = pt!(0, 0);
            self.current_page = location;
            self.update_results_bar(rq);
            self.update_bottom_bar(rq);
            self.update(None, hub, rq, context);
        }
    }

    fn update_bottom_bar(&mut self, rq: &mut RenderQueue) {
        if let Some(index) = locate::<BottomBar>(self) {
            let current_page = self.current_page;
            let mut doc = self.doc.lock().unwrap();
            let rtoc = self.toc().or_else(|| doc.toc());
            let chapter = rtoc.as_ref().and_then(|toc| doc.chapter(current_page, toc));
            let title = chapter.map(|(c, _)| c.title.clone())
                               .unwrap_or_default();
            let progress = chapter.map(|(_, p)| p)
                                  .unwrap_or_default();
            let bottom_bar = self.children[index].as_mut().downcast_mut::<BottomBar>().unwrap();
            let neighbors = Neighbors {
                previous_page: doc.resolve_location(Location::Previous(current_page)),
                next_page: doc.resolve_location(Location::Next(current_page)),
            };
            bottom_bar.update_chapter_label(title, progress, rq);
            bottom_bar.update_page_label(self.current_page, self.pages_count, rq);
            bottom_bar.update_icons(&neighbors, rq);
        }
    }

    fn update_tool_bar(&mut self, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate::<ToolBar>(self) {
            let tool_bar = self.children[index].as_mut().downcast_mut::<ToolBar>().unwrap();
            let settings = &context.settings;
            if self.reflowable {
                let font_family = self.info.reader.as_ref()
                                      .and_then(|r| r.font_family.clone())
                                      .unwrap_or_else(|| settings.reader.font_family.clone());
                tool_bar.update_font_family(font_family, rq);
                let font_size = self.info.reader.as_ref()
                                    .and_then(|r| r.font_size)
                                    .unwrap_or(settings.reader.font_size);
                tool_bar.update_font_size_slider(font_size, rq);
                let text_align = self.info.reader.as_ref()
                                    .and_then(|r| r.text_align)
                                    .unwrap_or(settings.reader.text_align);
                tool_bar.update_text_align_icon(text_align, rq);
                let line_height = self.info.reader.as_ref()
                                      .and_then(|r| r.line_height)
                                      .unwrap_or(settings.reader.line_height);
                tool_bar.update_line_height(line_height, rq);
            } else {
                tool_bar.update_contrast_exponent_slider(self.contrast.exponent, rq);
                tool_bar.update_contrast_gray_slider(self.contrast.gray, rq);
            }
            let reflowable = self.reflowable;
            let margin_width = self.info.reader.as_ref()
                                   .and_then(|r| if reflowable { r.margin_width } else { r.screen_margin_width })
                                   .unwrap_or_else(|| if reflowable { settings.reader.margin_width } else { 0 });
            tool_bar.update_margin_width(margin_width, rq);
        }
        if let Some(index) = locate_by_id(self, ViewId::TextPanel) {
            let state = self.text_state(context);
            if let Some(panel) = self.children[index].downcast_mut::<crate::view::inoink::text_panel::TextPanel>() {
                panel.update(state, rq);
            }
        }
    }

    fn update_results_bar(&mut self, rq: &mut RenderQueue) {
        if self.search.is_none() {
            return;
        }
        let (count, current_page, pages_count) = {
            let s = self.search.as_ref().unwrap();
            (s.results_count, s.current_page, s.highlights.len())
        };
        if let Some(index) = locate::<ResultsBar>(self) {
            let results_bar = self.child_mut(index).downcast_mut::<ResultsBar>().unwrap();
            results_bar.update_results_label(count, rq);
            results_bar.update_page_label(current_page, pages_count, rq);
            results_bar.update_icons(current_page, pages_count, rq);
        }
    }

    #[inline]
    fn update_noninverted_regions(&mut self, inverted: bool) {
        self.noninverted_regions.clear();
        if inverted {
            for chunk in &self.chunks {
                if let Some((images, _)) = self.doc.lock().unwrap().images(Location::Exact(chunk.location)) {
                    self.noninverted_regions.insert(chunk.location, images);
                }
            }
        }
    }

    #[inline]
    fn update_annotations(&mut self) {
        self.annotations.clear();
        if let Some(annotations) = self.info.reader.as_ref().map(|r| &r.annotations).filter(|a| !a.is_empty()) {
            for chunk in &self.chunks {
                let words = &self.text[&chunk.location];
                if words.is_empty() {
                    continue;
                }
                for annot in annotations {
                    let [start, end] = annot.selection;
                    if start <= words[words.len()-1].location && end >= words[0].location {
                        self.annotations.entry(chunk.location)
                            .or_insert_with(Vec::new)
                            .push(annot.clone());
                    }
                }
            }
        }
    }

    fn update(&mut self, update_mode: Option<UpdateMode>, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        self.page_turns += 1;
        let update_mode = update_mode.unwrap_or_else(|| {
            let pair = context.settings.reader.refresh_rate.by_kind
                                       .get(&self.info.file.kind)
                                       .unwrap_or_else(|| &context.settings.reader.refresh_rate.global);
            let refresh_rate = if context.fb.inverted() { pair.inverted } else { pair.regular };
            if refresh_rate == 0 || self.page_turns % (refresh_rate as usize) != 0 {
                UpdateMode::Partial
            } else {
                UpdateMode::Full
            }
        });

        self.chunks.clear();
        let mut location = self.current_page;
        let smw = self.view_port.margin_width;
        let content = self.content_rect();

        match self.view_port.zoom_mode {
            ZoomMode::FitToPage => {
                self.load_pixmap(location);
                self.load_text(location);
                let Resource { frame, scale, .. } = self.cache[&location];
                let dx = (content.width() as i32 - frame.width() as i32) / 2;
                let dy = (content.height() as i32 - frame.height() as i32) / 2;
                self.chunks.push(RenderChunk { frame, location, position: content.min + pt!(dx, dy), scale });
            },
            ZoomMode::FitToWidth => match self.view_port.scroll_mode {
                ScrollMode::Screen => {
                    let available_height = content.height() as i32 - 2 * smw;
                    let mut height = 0;
                    while height < available_height {
                        self.load_pixmap(location);
                        self.load_text(location);
                        let Resource { mut frame, scale, .. } = self.cache[&location];
                        if location == self.current_page {
                            frame.min.y += self.view_port.page_offset.y;
                        }
                        let position = content.min + pt!(smw, smw + height);
                        self.chunks.push(RenderChunk { frame, location, position, scale });
                        height += frame.height() as i32;
                        if let Ok(mut doc) = self.doc.lock() {
                            if let Some(next_location) = doc.resolve_location(Location::Next(location)) {
                                location = next_location;
                            } else {
                                break;
                            }
                        }
                    }
                    if height > available_height {
                        if let Some(last_chunk) = self.chunks.last_mut() {
                            last_chunk.frame.max.y -= height - available_height;
                            let mut doc = self.doc.lock().unwrap();
                            if let Some((lines, _)) = doc.lines(Location::Exact(last_chunk.location)) {
                                let pixmap_frame = self.cache[&last_chunk.location].frame;
                                if let Some(mut y_pos) = find_cut(&pixmap_frame, last_chunk.frame.max.y, last_chunk.scale, LinearDir::Backward, &lines) {
                                    y_pos = y_pos.clamp(pixmap_frame.min.y, pixmap_frame.max.y - 1);
                                    last_chunk.frame.max.y = y_pos;
                                }
                            }
                        }
                        let actual_height: i32 = self.chunks.iter().map(|c| c.frame.height() as i32).sum();
                        let dy = (available_height - actual_height) / 2;
                        for chunk in &mut self.chunks {
                            chunk.position.y += dy;
                        }
                    }
                },
                ScrollMode::Page => {
                    self.load_pixmap(location);
                    self.load_text(location);
                    let available_height = content.height() as i32 - 2 * smw;
                    let Resource { mut frame, scale, .. } = self.cache[&location];
                    frame.min.y += self.view_port.page_offset.y;
                    frame.max.y = (frame.min.y + available_height).min(frame.max.y);
                    let position = content.min + pt!(smw, smw + (available_height - frame.height() as i32) / 2);
                    self.chunks.push(RenderChunk { frame, location, position, scale });
                },
            },
            ZoomMode::Custom(_) => {
                self.load_pixmap(location);
                self.load_text(location);
                let Resource { frame, scale, .. } = self.cache[&location];
                let vpw = content.width() as i32 - 2 * smw;
                let vph = content.height() as i32 - 2 * smw;
                let vpr = rect![pt!(0), pt!(vpw, vph)] + self.view_port.page_offset + frame.min;
                if let Some(rect) = frame.intersection(&vpr) {
                    let position = content.min + pt!(smw) + rect.min - vpr.min;
                    self.chunks.push(RenderChunk { frame: rect, location, position, scale });
                }
            },
        }

        // While a slider is dragged the page above the panel follows without waiting for the
        // previous update (the panel itself is left alone until the release refresh).
        let live = self.live_text.is_some();
        if live {
            let mut area = content;
            if let Some(index) = locate_by_id(self, ViewId::TextPanel) {
                area.max.y = self.child(index).rect().min.y;
            }
            rq.add(RenderData::no_wait(self.id, area, update_mode));
        } else {
            rq.add(RenderData::new(self.id, self.rect, update_mode));
        }
        let first_location = self.chunks.first().map(|c| c.location).unwrap();
        let last_location = self.chunks.last().map(|c| c.location).unwrap();

        while self.cache.len() > 3 {
            let left_count = self.cache.range(..first_location).count();
            let right_count = self.cache.range(last_location+1..).count();
            let extremum = if left_count >= right_count {
                self.cache.keys().next().cloned().unwrap()
            } else {
                self.cache.keys().next_back().cloned().unwrap()
            };
            self.cache.remove(&extremum);
        }

        self.update_annotations();
        self.update_noninverted_regions(context.fb.inverted());

        if self.footer_options.enabled {
            self.page_pos = self.doc.lock().unwrap().page_position(self.current_page);
        }
        if self.article.is_some() {
            let next = self.doc.lock().unwrap().resolve_location(Location::Next(last_location));
            self.progress = next.map(|n| n as f32 / self.pages_count.max(1) as f32).unwrap_or(1.0).clamp(0.0, 1.0);
            // Back on the page a jump left: nothing to return to any more.
            while self.history.back() == Some(&self.current_page) {
                self.history.pop_back();
            }
            self.return_label = self.compute_return_label();
        }
        if self.footer_options.enabled {
            // The normal full-reader repaint already includes the footer. A live text change
            // only repaints the portion of the page above the panel.
            if let Some((id, rect)) = self.refresh_footer(context) {
                if live {
                    rq.add(RenderData::no_wait(id, rect, update_mode));
                }
            }
        }

        if !live && (self.view_port.zoom_mode == ZoomMode::FitToPage ||
                     self.view_port.zoom_mode == ZoomMode::FitToWidth) {
            let doc2 = self.doc.clone();
            let hub2 = hub.clone();
            thread::spawn(move || {
                let mut doc = doc2.lock().unwrap();
                if let Some(next_location) = doc.resolve_location(Location::Next(last_location)) {
                    hub2.send(Event::LoadPixmap(next_location)).ok();
                }
            });
            let doc3 = self.doc.clone();
            let hub3 = hub.clone();
            thread::spawn(move || {
                let mut doc = doc3.lock().unwrap();
                if let Some(previous_location) = doc.resolve_location(Location::Previous(first_location)) {
                    hub3.send(Event::LoadPixmap(previous_location)).ok();
                }
            });
        }
    }

    fn search(&mut self, text: &str, query: Regex, hub: &Hub, rq: &mut RenderQueue) {
        let s = Search {
            query: text.to_string(),
            .. Default::default()
        };

        let hub2 = hub.clone();
        let doc2 = Arc::clone(&self.doc);
        let running = Arc::clone(&s.running);
        let current_page = self.current_page;
        let search_direction = self.search_direction;
        let ws = word_separator(&self.info.language);

        thread::spawn(move || {
            let mut loc = Location::Exact(current_page);
            let mut started = false;

            loop {
                if !running.load(AtomicOrdering::Relaxed) {
                    break;
                }

                let mut doc = doc2.lock().unwrap();
                let mut text = String::new();
                let mut rects = BTreeMap::new();

                if let Some(location) = doc.resolve_location(loc) {
                    if location == current_page && started {
                        break;
                    }
                    if let Some((ref words, _)) = doc.words(Location::Exact(location)) {
                        for word in words {
                            if !running.load(AtomicOrdering::Relaxed) {
                                break;
                            }
                            if text.ends_with('\u{00AD}') {
                                text.pop();
                            } else if !text.ends_with('-') && !text.is_empty() {
                                text.push_str(ws);
                            }
                            rects.insert(text.len(), word.rect);
                            text += &word.text;
                        }
                        for m in query.find_iter(&text) {
                            if let Some((first, _)) = rects.range(..= m.start()).next_back() {
                                let mut match_rects = Vec::new();
                                for (_, rect) in rects.range(*first .. m.end()) {
                                    match_rects.push(*rect);
                                }
                                hub2.send(Event::SearchResult(location, match_rects)).ok();
                            }
                        }
                    }
                    loc = match search_direction {
                        LinearDir::Forward => Location::Next(location),
                        LinearDir::Backward => Location::Previous(location),
                    };
                } else {
                    loc = match search_direction {
                        LinearDir::Forward => Location::Exact(0),
                        LinearDir::Backward => Location::Exact(doc.pages_count()-1),
                    };
                }

                started = true;
            }

            running.store(false, AtomicOrdering::Relaxed);
            hub2.send(Event::EndOfSearch).ok();
        });

        if self.search.is_some() {
            self.render_results(rq);
        }

        self.search = Some(s);
    }

    fn bottom_chrome_start(&self) -> usize {
        locate::<TopBar>(self).or_else(|| locate::<ArticleBar>(self)).map_or(0, |i| i + 2)
    }

    fn toggle_keyboard(&mut self, enable: bool, id: Option<ViewId>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let start_index = self.bottom_chrome_start();
        if let Some(index) = locate::<Keyboard>(self) {
            if enable {
                return;
            }

            let mut rect = *self.child(index).rect();
            rect.absorb(self.child(index-1).rect());

            if index == start_index + 1 {
                rect.absorb(self.child(index+1).rect());
                self.children.drain(index - 1 ..= index + 1);
                rq.add(RenderData::expose(rect, UpdateMode::Gui));
            } else {
                self.children.drain(index - 1 ..= index);

                let y_min = self.child(start_index).rect().min.y;
                let delta_y = rect.height() as i32;

                for i in start_index..index-1 {
                    let shifted_rect = *self.child(i).rect() + pt!(0, delta_y);
                    self.child_mut(i).resize(shifted_rect, hub, rq, context);
                    rq.add(RenderData::new(self.child(i).id(), shifted_rect, UpdateMode::Gui));
                }

                let rect = rect![self.rect.min.x, y_min, self.rect.max.x, y_min + delta_y];
                rq.add(RenderData::expose(rect, UpdateMode::Gui));
            }

            context.kb_rect = Rectangle::default();
            hub.send(Event::Focus(None)).ok();
        } else {
            if !enable {
                return;
            }

            let dpi = CURRENT_DEVICE.dpi;
            let (small_height, big_height) = (scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32,
                                              scale_by_dpi(BIG_BAR_HEIGHT, dpi) as i32);
            let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let (small_thickness, big_thickness) = halves(thickness);

            let content = self.interaction_content_rect();
            let mut kb_rect = rect![self.rect.min.x,
                                    content.max.y - (small_height + 3 * big_height) as i32 + big_thickness,
                                    self.rect.max.x,
                                    content.max.y - small_height - small_thickness];

            let number = matches!(id, Some(ViewId::GoToPageInput) |
                                      Some(ViewId::GoToResultsPageInput) |
                                      Some(ViewId::NamePageInput));

            let bottom_separator = rlocate::<Filler>(self).filter(|i| *i >= start_index);
            let index = bottom_separator.unwrap_or(start_index);

            if bottom_separator.is_none() {
                let separator = Filler::new(rect![self.rect.min.x, kb_rect.max.y,
                                                  self.rect.max.x, kb_rect.max.y + thickness],
                                            BLACK);
                self.children.insert(index, Box::new(separator) as Box<dyn View>);
            }

            let keyboard = Keyboard::new(&mut kb_rect, number, context);
            self.children.insert(index, Box::new(keyboard) as Box<dyn View>);

            let separator = Filler::new(rect![self.rect.min.x, kb_rect.min.y - thickness,
                                              self.rect.max.x, kb_rect.min.y],
                                        BLACK);
            self.children.insert(index, Box::new(separator) as Box<dyn View>);

            if bottom_separator.is_none() {
                for i in index..index+3 {
                    rq.add(RenderData::new(self.child(i).id(), *self.child(i).rect(), UpdateMode::Gui));
                }
            } else {
                for i in index..index+2 {
                    rq.add(RenderData::new(self.child(i).id(), *self.child(i).rect(), UpdateMode::Gui));
                }

                let delta_y = kb_rect.height() as i32 + thickness;

                for i in start_index..index {
                    let shifted_rect = *self.child(i).rect() + pt!(0, -delta_y);
                    self.child_mut(i).resize(shifted_rect, hub, rq, context);
                    rq.add(RenderData::new(self.child(i).id(), shifted_rect, UpdateMode::Gui));
                }
            }
        }
    }

    fn toggle_tool_bar(&mut self, enable: bool, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate::<ToolBar>(self) {
            if enable {
                return;
            }

            let mut rect = *self.child(index).rect();
            rect.absorb(self.child(index - 1).rect());
            self.children.drain(index - 1 ..= index);
            rq.add(RenderData::expose(rect, UpdateMode::Gui));
        } else {
            if !enable {
                return;
            }

            let dpi = CURRENT_DEVICE.dpi;
            let big_height = scale_by_dpi(BIG_BAR_HEIGHT, dpi) as i32;
            let tb_height = 2 * big_height;

            let sp_rect = *self.child(2).rect() - pt!(0, tb_height as i32);

            let tool_bar = ToolBar::new(rect![self.rect.min.x,
                                              sp_rect.max.y,
                                              self.rect.max.x,
                                              sp_rect.max.y + tb_height as i32],
                                        self.reflowable,
                                        self.info.reader.as_ref(),
                                        &context.settings.reader);
            self.children.insert(2, Box::new(tool_bar) as Box<dyn View>);

            let separator = Filler::new(sp_rect, BLACK);
            self.children.insert(2, Box::new(separator) as Box<dyn View>);
        }
    }

    fn toggle_results_bar(&mut self, enable: bool, rq: &mut RenderQueue, _context: &mut Context) {
        if let Some(index) = locate::<ResultsBar>(self) {
            if enable {
                return;
            }

            let mut rect = *self.child(index).rect();
            rect.absorb(self.child(index - 1).rect());
            self.children.drain(index - 1 ..= index);
            rq.add(RenderData::expose(rect, UpdateMode::Gui));
        } else {
            if !enable {
                return;
            }

            let dpi = CURRENT_DEVICE.dpi;
            let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let small_height = scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32;
            let index = self.bottom_chrome_start();

            let sp_rect = *self.child(index).rect() - pt!(0, small_height);
            let y_min = sp_rect.max.y;
            let mut rect = rect![self.rect.min.x, y_min,
                                 self.rect.max.x, y_min + small_height - thickness];

            if let Some(ref s) = self.search {
                let results_bar = ResultsBar::new(rect, s.current_page,
                                                  s.highlights.len(), s.results_count,
                                                  !s.running.load(AtomicOrdering::Relaxed));
                self.children.insert(index, Box::new(results_bar) as Box<dyn View>);
                let separator = Filler::new(sp_rect, BLACK);
                self.children.insert(index, Box::new(separator) as Box<dyn View>);
                rect.absorb(&sp_rect);
                rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
            }
        }
    }

    fn toggle_search_bar(&mut self, enable: bool, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate::<SearchBar>(self) {
            if enable {
                return;
            }

            if let Some(ViewId::ReaderSearchInput) = self.focus {
                self.toggle_keyboard(false, None, hub, rq, context);
            }

            if locate::<TopBar>(self).is_some() {
                self.toggle_bars(Some(false), hub, rq, context);
            } else {
                let mut rect = *self.child(index).rect();
                rect.absorb(self.child(index-1).rect());
                rect.absorb(self.child(index+1).rect());
                self.children.drain(index - 1 ..= index + 1);
                rq.add(RenderData::expose(rect, UpdateMode::Gui));
            }
        } else {
            if !enable {
                return;
            }

            self.toggle_tool_bar(false, rq, context);

            let dpi = CURRENT_DEVICE.dpi;
            let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let (small_thickness, big_thickness) = halves(thickness);
            let small_height = scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32;
            let index = self.bottom_chrome_start();

            let standalone = locate::<TopBar>(self).is_none();
            let content = self.interaction_content_rect();

            if standalone {
                let sp_rect = rect![self.rect.min.x, content.max.y - small_height - small_thickness,
                                    self.rect.max.x, content.max.y - small_height + big_thickness];
                let separator = Filler::new(sp_rect, BLACK);
                self.children.insert(index, Box::new(separator) as Box<dyn View>);
            }

            let sp_rect = rect![self.rect.min.x, content.max.y - 2 * small_height - small_thickness,
                                self.rect.max.x, content.max.y - 2 * small_height + big_thickness];
            let y_min = sp_rect.max.y;
            let rect = rect![self.rect.min.x, y_min,
                             self.rect.max.x, y_min + small_height - thickness];
            let search_bar = SearchBar::new(rect, ViewId::ReaderSearchInput, "", "", context);
            self.children.insert(index, Box::new(search_bar) as Box<dyn View>);

            let separator = Filler::new(sp_rect, BLACK);
            self.children.insert(index, Box::new(separator) as Box<dyn View>);

            rq.add(RenderData::new(self.child(index).id(), *self.child(index).rect(), UpdateMode::Gui));
            rq.add(RenderData::new(self.child(index+1).id(), *self.child(index+1).rect(), UpdateMode::Gui));

            if standalone {
                rq.add(RenderData::new(self.child(index+2).id(), *self.child(index+2).rect(), UpdateMode::Gui));
            }

            self.toggle_keyboard(true, Some(ViewId::ReaderSearchInput), hub, rq, context);
            hub.send(Event::Focus(Some(ViewId::ReaderSearchInput))).ok();
        }
    }

    fn toggle_bars(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if self.article.is_some() || self.web.is_some() {
            self.toggle_article_bar(enable, hub, rq, context);
            return;
        }

        if let Some(top_index) = locate::<TopBar>(self) {
            if let Some(true) = enable {
                return;
            }

            if let Some(bottom_index) = locate::<BottomBar>(self) {
                let mut top_rect = *self.child(top_index).rect();
                top_rect.absorb(self.child(top_index+1).rect());
                let mut bottom_rect = *self.child(bottom_index).rect();
                for i in top_index+2 .. bottom_index {
                    bottom_rect.absorb(self.child(i).rect());
                }

                self.children.drain(top_index..=bottom_index);

                rq.add(RenderData::expose(top_rect, UpdateMode::Gui));
                rq.add(RenderData::expose(bottom_rect, UpdateMode::Gui));
                hub.send(Event::Focus(None)).ok();
            }
        } else {
            if let Some(false) = enable {
                return;
            }

            let dpi = CURRENT_DEVICE.dpi;
            let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let (small_thickness, big_thickness) = halves(thickness);
            let (small_height, big_height) = (scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32,
                                              scale_by_dpi(BIG_BAR_HEIGHT, dpi) as i32);

            let mut doc = self.doc.lock().unwrap();
            let mut index = 0;

            let top_bar = TopBar::new(rect![self.rect.min.x,
                                            self.rect.min.y,
                                            self.rect.max.x,
                                            self.rect.min.y + small_height - small_thickness],
                                      Event::Back,
                                      self.info.title(),
                                      context);

            self.children.insert(index, Box::new(top_bar) as Box<dyn View>);
            index += 1;

            let separator = Filler::new(rect![self.rect.min.x,
                                              self.rect.min.y + small_height - small_thickness,
                                              self.rect.max.x,
                                              self.rect.min.y + small_height + big_thickness],
                                        BLACK);
            self.children.insert(index, Box::new(separator) as Box<dyn View>);
            index += 1;

            if let Some(ref s) = self.search {
                if let Some(sindex) = rlocate::<SearchBar>(self) {
                    index = sindex + 2;
                } else {
                    let separator = Filler::new(rect![self.rect.min.x,
                                                      self.rect.max.y - 3 * small_height - small_thickness,
                                                      self.rect.max.x,
                                                      self.rect.max.y - 3 * small_height + big_thickness],
                                                BLACK);
                    self.children.insert(index, Box::new(separator) as Box<dyn View>);
                    index += 1;

                    let results_bar = ResultsBar::new(rect![self.rect.min.x,
                                                            self.rect.max.y - 3 * small_height + big_thickness,
                                                            self.rect.max.x,
                                                            self.rect.max.y - 2 * small_height - small_thickness],
                                                      s.current_page, s.highlights.len(),
                                                      s.results_count, !s.running.load(AtomicOrdering::Relaxed));
                    self.children.insert(index, Box::new(results_bar) as Box<dyn View>);
                    index += 1;

                    let separator = Filler::new(rect![self.rect.min.x,
                                                      self.rect.max.y - 2 * small_height - small_thickness,
                                                      self.rect.max.x,
                                                      self.rect.max.y - 2 * small_height + big_thickness],
                                                BLACK);
                    self.children.insert(index, Box::new(separator) as Box<dyn View>);
                    index += 1;

                    let search_bar = SearchBar::new(rect![self.rect.min.x,
                                                          self.rect.max.y - 2 * small_height + big_thickness,
                                                          self.rect.max.x,
                                                          self.rect.max.y - small_height - small_thickness],
                                                    ViewId::ReaderSearchInput,
                                                    "", &s.query, context);
                    self.children.insert(index, Box::new(search_bar) as Box<dyn View>);
                    index += 1;
                }
            } else {
                let tb_height = 2 * big_height;
                let separator = Filler::new(rect![self.rect.min.x,
                                                  self.rect.max.y - (small_height + tb_height) as i32 - small_thickness,
                                                  self.rect.max.x,
                                                  self.rect.max.y - (small_height + tb_height) as i32 + big_thickness],
                                            BLACK);
                self.children.insert(index, Box::new(separator) as Box<dyn View>);
                index += 1;

                let tool_bar = ToolBar::new(rect![self.rect.min.x,
                                                  self.rect.max.y - (small_height + tb_height) as i32 + big_thickness,
                                                  self.rect.max.x,
                                                  self.rect.max.y - small_height - small_thickness],
                                            self.reflowable,
                                            self.info.reader.as_ref(),
                                            &context.settings.reader);
                self.children.insert(index, Box::new(tool_bar) as Box<dyn View>);
                index += 1;
            }

            let separator = Filler::new(rect![self.rect.min.x,
                                              self.rect.max.y - small_height - small_thickness,
                                              self.rect.max.x,
                                              self.rect.max.y - small_height + big_thickness],
                                        BLACK);
            self.children.insert(index, Box::new(separator) as Box<dyn View>);
            index += 1;

            let neighbors = Neighbors {
                previous_page: doc.resolve_location(Location::Previous(self.current_page)),
                next_page: doc.resolve_location(Location::Next(self.current_page)),
            };

            let bottom_bar = BottomBar::new(rect![self.rect.min.x,
                                                  self.rect.max.y - small_height + big_thickness,
                                                  self.rect.max.x,
                                                  self.rect.max.y],
                                            doc.as_mut(),
                                            self.toc(),
                                            self.current_page,
                                            self.pages_count,
                                            &neighbors,
                                            self.synthetic);
            self.children.insert(index, Box::new(bottom_bar) as Box<dyn View>);

            for i in 0..=index {
                rq.add(RenderData::new(self.child(i).id(), *self.child(i).rect(), UpdateMode::Gui));
            }
        }
    }

    fn toggle_margin_cropper(&mut self, enable: bool, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate::<MarginCropper>(self) {
            if enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if !enable {
                return;
            }

            self.toggle_bars(Some(false), hub, rq, context);

            let dpi = CURRENT_DEVICE.dpi;
            let padding = scale_by_dpi(BUTTON_DIAMETER / 2.0, dpi) as i32;
            let pixmap_rect = rect![self.rect.min + pt!(padding),
                                    self.rect.max - pt!(padding)];

            let margin = self.info.reader.as_ref()
                             .and_then(|r| r.cropping_margins.as_ref()
                                            .map(|c| c.margin(self.current_page)))
                             .cloned().unwrap_or_default();

            let mut doc = self.doc.lock().unwrap();
            let (pixmap, _) = build_pixmap(&pixmap_rect, doc.as_mut(), self.current_page);

            let margin_cropper = MarginCropper::new(self.rect, pixmap, &margin, context);
            rq.add(RenderData::new(margin_cropper.id(), *margin_cropper.rect(), UpdateMode::Gui));
            self.children.push(Box::new(margin_cropper) as Box<dyn View>);
        }
    }

    fn toggle_edit_note(&mut self, text: Option<String>, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::EditNote) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);

            if self.focus.map(|focus_id| focus_id == ViewId::EditNoteInput).unwrap_or(false) {
                self.toggle_keyboard(false, None, hub, rq, context);
            }
        } else {
            if let Some(false) = enable {
                return;
            }

            let mut edit_note = NamedInput::new("Note".to_string(), ViewId::EditNote, ViewId::EditNoteInput, 32, context);
            if let Some(text) = text.as_ref() {
                edit_note.set_text(text, &mut RenderQueue::new(), context);
            }

            rq.add(RenderData::new(edit_note.id(), *edit_note.rect(), UpdateMode::Gui));
            hub.send(Event::Focus(Some(ViewId::EditNoteInput))).ok();

            self.children.push(Box::new(edit_note) as Box<dyn View>);
        }
    }

    fn toggle_name_page(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::NamePage) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);

            if self.focus.map(|focus_id| focus_id == ViewId::NamePageInput).unwrap_or(false) {
                self.toggle_keyboard(false, None, hub, rq, context);
            }
        } else {
            if let Some(false) = enable {
                return;
            }

            let name_page = NamedInput::new("Name page".to_string(), ViewId::NamePage, ViewId::NamePageInput, 4, context);
            rq.add(RenderData::new(name_page.id(), *name_page.rect(), UpdateMode::Gui));
            hub.send(Event::Focus(Some(ViewId::NamePageInput))).ok();

            self.children.push(Box::new(name_page) as Box<dyn View>);
        }
    }

    fn toggle_go_to_page(&mut self, enable: Option<bool>, id: ViewId, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let (text, input_id) = if id == ViewId::GoToPage {
            ("Go to page", ViewId::GoToPageInput)
        } else {
            ("Go to results page", ViewId::GoToResultsPageInput)
        };

        if let Some(index) = locate_by_id(self, id) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);

            if self.focus.map(|focus_id| focus_id == input_id).unwrap_or(false) {
                self.toggle_keyboard(false, None, hub, rq, context);
            }
        } else {
            if let Some(false) = enable {
                return;
            }

            let go_to_page = NamedInput::new(text.to_string(), id, input_id, 4, context);
            rq.add(RenderData::new(go_to_page.id(), *go_to_page.rect(), UpdateMode::Gui));
            hub.send(Event::Focus(Some(input_id))).ok();

            self.children.push(Box::new(go_to_page) as Box<dyn View>);
        }
    }

    pub fn toggle_annotation_menu(&mut self, annot: &Annotation, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::AnnotationMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let sel = annot.selection;
            let mut entries = Vec::new();

            if annot.note.is_empty() {
                entries.push(EntryKind::Command("Remove Highlight".to_string(), EntryId::RemoveAnnotation(sel)));
                entries.push(EntryKind::Separator);
                entries.push(EntryKind::Command("Add Note".to_string(), EntryId::EditAnnotationNote(sel)));
            } else {
                entries.push(EntryKind::Command("Remove Annotation".to_string(), EntryId::RemoveAnnotation(sel)));
                entries.push(EntryKind::Separator);
                entries.push(EntryKind::Command("Edit Note".to_string(), EntryId::EditAnnotationNote(sel)));
                entries.push(EntryKind::Command("Remove Note".to_string(), EntryId::RemoveAnnotationNote(sel)));
            }

            entries.push(EntryKind::Separator);
            entries.push(EntryKind::SubMenu("Style".to_string(), inoink::highlight::HighlightStyle::ALL.into_iter()
                .map(|s| EntryKind::RadioButton(s.label().to_string(), EntryId::HighlightStyle(sel, s), s == annot.style)).collect()));
            if CURRENT_DEVICE.color_samples() > 1 {
                entries.push(EntryKind::SubMenu("Colour".to_string(), inoink::highlight::HighlightColor::ALL.into_iter()
                    .map(|c| EntryKind::RadioButton(c.label().to_string(), EntryId::HighlightColor(sel, c), c == annot.color)).collect()));
            }

            let selection_menu = Menu::new(rect, ViewId::AnnotationMenu, MenuKind::Contextual, entries, context);
            rq.add(RenderData::new(selection_menu.id(), *selection_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(selection_menu) as Box<dyn View>);
        }
    }

    pub fn toggle_selection_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::SelectionMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }
            let mut entries = vec![
                EntryKind::Command("Highlight".to_string(), EntryId::HighlightSelection),
                EntryKind::Command("Add Note".to_string(), EntryId::AnnotateSelection)
            ];

            if self.article.is_none() {
                entries.push(EntryKind::Separator);
                entries.push(EntryKind::Command("Define".to_string(), EntryId::DefineSelection));
                entries.push(EntryKind::Command("Search".to_string(), EntryId::SearchForSelection));

                if self.info.reader.as_ref().map_or(false, |r| !r.page_names.is_empty()) {
                    entries.push(EntryKind::Command("Go To".to_string(), EntryId::GoToSelectedPageName));
                }
            }

            entries.push(EntryKind::Separator);
            entries.push(EntryKind::Command("Adjust Selection".to_string(), EntryId::AdjustSelection));

            let selection_menu = Menu::new(rect, ViewId::SelectionMenu, MenuKind::Contextual, entries, context);
            rq.add(RenderData::new(selection_menu.id(), *selection_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(selection_menu) as Box<dyn View>);
        }
    }

    pub fn toggle_title_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::TitleMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let zoom_mode = self.view_port.zoom_mode;
            let scroll_mode = self.view_port.scroll_mode;
            let sf = if let ZoomMode::Custom(sf) = zoom_mode { sf } else { 1.0 };

            let mut entries = if self.reflowable {
                vec![EntryKind::SubMenu("Zoom Mode".to_string(), vec![
                     EntryKind::RadioButton("Fit to Page".to_string(),
                                            EntryId::SetZoomMode(ZoomMode::FitToPage),
                                            zoom_mode == ZoomMode::FitToPage),
                     EntryKind::RadioButton(format!("Custom ({:.1}%)", 100.0 * sf),
                                            EntryId::SetZoomMode(ZoomMode::Custom(sf)),
                                            zoom_mode == ZoomMode::Custom(sf))])]
            } else {
                vec![EntryKind::SubMenu("Zoom Mode".to_string(), vec![
                     EntryKind::RadioButton("Fit to Page".to_string(),
                                            EntryId::SetZoomMode(ZoomMode::FitToPage),
                                            zoom_mode == ZoomMode::FitToPage),
                     EntryKind::RadioButton("Fit to Width".to_string(),
                                            EntryId::SetZoomMode(ZoomMode::FitToWidth),
                                            zoom_mode == ZoomMode::FitToWidth),
                     EntryKind::RadioButton(format!("Custom ({:.1}%)", 100.0 * sf),
                                            EntryId::SetZoomMode(ZoomMode::Custom(sf)),
                                            zoom_mode == ZoomMode::Custom(sf))])]
            };

            entries.push(EntryKind::SubMenu("Scroll Mode".to_string(), vec![
                 EntryKind::RadioButton("Screen".to_string(),
                                        EntryId::SetScrollMode(ScrollMode::Screen),
                                        scroll_mode == ScrollMode::Screen),
                 EntryKind::RadioButton("Page".to_string(),
                                        EntryId::SetScrollMode(ScrollMode::Page),
                                        scroll_mode == ScrollMode::Page)]));

            if self.ephemeral {
                entries.push(EntryKind::Command("Save".to_string(), EntryId::Save));
            }

            if self.info.reader.as_ref().map_or(false, |r| !r.annotations.is_empty()) {
                entries.push(EntryKind::Command("Annotations".to_string(), EntryId::Annotations));
            }

            if self.info.reader.as_ref().map_or(false, |r| !r.bookmarks.is_empty()) {
                entries.push(EntryKind::Command("Bookmarks".to_string(), EntryId::Bookmarks));
            }

            if !entries.is_empty() {
                entries.push(EntryKind::Separator);
            }

            entries.push(EntryKind::CheckBox("Apply Dithering".to_string(),
                                             EntryId::ToggleDithered,
                                             context.fb.dithered()));

            let mut title_menu = Menu::new(rect, ViewId::TitleMenu, MenuKind::DropDown, entries, context);
            title_menu.child_mut(1)
                      .downcast_mut::<MenuEntry>().unwrap()
                      .set_disabled(zoom_mode != ZoomMode::FitToWidth, rq);

            rq.add(RenderData::new(title_menu.id(), *title_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(title_menu) as Box<dyn View>);
        }
    }

    fn toggle_font_family_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::FontFamilyMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let families = reading_family_names(&context.settings.reader.font_path);
            // Each family is listed in its own face.
            context.fonts.load_reading_faces(families.iter().map(String::as_str), &context.settings.reader.font_path);
            let current_family = self.info.reader.as_ref()
                                     .and_then(|r| r.font_family.clone())
                                     .unwrap_or_else(|| context.settings.reader.font_family.clone());
            let entries = families.iter().map(|f| EntryKind::RadioButton(f.clone(),
                                                                         EntryId::SetFontFamily(f.clone()),
                                                                         *f == current_family)).collect();
            let font_family_menu = Menu::new(rect, ViewId::FontFamilyMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(font_family_menu.id(), *font_family_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(font_family_menu) as Box<dyn View>);
        }
    }

    fn toggle_font_size_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::FontSizeMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let font_size = self.info.reader.as_ref().and_then(|r| r.font_size)
                                .unwrap_or(context.settings.reader.font_size);
            let min_font_size = context.settings.reader.font_size / 2.0;
            let max_font_size = 3.0 * context.settings.reader.font_size / 2.0;
            let entries = (0..=20).filter_map(|v| {
                let fs = font_size - 1.0 + v as f32 / 10.0;
                if fs >= min_font_size && fs <= max_font_size {
                    Some(EntryKind::RadioButton(format!("{:.1}", fs),
                                                EntryId::SetFontSize(v),
                                                (fs - font_size).abs() < 0.05))
                } else {
                    None
                }
            }).collect();
            let font_size_menu = Menu::new(rect, ViewId::FontSizeMenu, MenuKind::Contextual, entries, context);
            rq.add(RenderData::new(font_size_menu.id(), *font_size_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(font_size_menu) as Box<dyn View>);
        }
    }

    fn toggle_text_align_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::TextAlignMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let text_align = self.info.reader.as_ref().and_then(|r| r.text_align)
                                .unwrap_or(context.settings.reader.text_align);
            let choices = [TextAlign::Justify, TextAlign::Left, TextAlign::Right, TextAlign::Center];
            let entries = choices.iter().map(|v| {
                EntryKind::RadioButton(v.to_string(),
                                       EntryId::SetTextAlign(*v),
                                       text_align == *v)
            }).collect();
            let text_align_menu = Menu::new(rect, ViewId::TextAlignMenu, MenuKind::Contextual, entries, context);
            rq.add(RenderData::new(text_align_menu.id(), *text_align_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(text_align_menu) as Box<dyn View>);
        }
    }

    fn toggle_line_height_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::LineHeightMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let line_height = self.info.reader.as_ref()
                                  .and_then(|r| r.line_height).unwrap_or(context.settings.reader.line_height);
            let entries = (0..=10).map(|x| {
                let lh = 1.0 + x as f32 / 10.0;
                EntryKind::RadioButton(format!("{:.1}", lh),
                                       EntryId::SetLineHeight(x),
                                       (lh - line_height).abs() < 0.05)
            }).collect();
            let line_height_menu = Menu::new(rect, ViewId::LineHeightMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(line_height_menu.id(), *line_height_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(line_height_menu) as Box<dyn View>);
        }
    }

    fn toggle_contrast_exponent_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::ContrastExponentMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let entries = (0..=8).map(|x| {
                let e = 1.0 + x as f32 / 2.0;
                EntryKind::RadioButton(format!("{:.1}", e),
                                       EntryId::SetContrastExponent(x),
                                       (e - self.contrast.exponent).abs() < f32::EPSILON)
            }).collect();
            let contrast_exponent_menu = Menu::new(rect, ViewId::ContrastExponentMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(contrast_exponent_menu.id(), *contrast_exponent_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(contrast_exponent_menu) as Box<dyn View>);
        }
    }

    fn toggle_contrast_gray_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::ContrastGrayMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let entries = (1..=6).map(|x| {
                let g = ((1 << 8) - (1 << (8 - x))) as f32;
                EntryKind::RadioButton(format!("{:.1}", g),
                                       EntryId::SetContrastGray(x),
                                       (g - self.contrast.gray).abs() < f32::EPSILON)
            }).collect();
            let contrast_gray_menu = Menu::new(rect, ViewId::ContrastGrayMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(contrast_gray_menu.id(), *contrast_gray_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(contrast_gray_menu) as Box<dyn View>);
        }
    }

    fn toggle_margin_width_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::MarginWidthMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let reflowable = self.reflowable;
            let margin_width = self.info.reader.as_ref()
                                   .and_then(|r| if reflowable { r.margin_width } else { r.screen_margin_width })
                                   .unwrap_or_else(|| if reflowable { context.settings.reader.margin_width } else { 0 });
            let min_margin_width = context.settings.reader.min_margin_width;
            let max_margin_width = context.settings.reader.max_margin_width;
            let entries = (min_margin_width..=max_margin_width).map(|mw|
                EntryKind::RadioButton(format!("{}", mw),
                                       EntryId::SetMarginWidth(mw),
                                       mw == margin_width)
            ).collect();
            let margin_width_menu = Menu::new(rect, ViewId::MarginWidthMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(margin_width_menu.id(), *margin_width_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(margin_width_menu) as Box<dyn View>);
        }
    }

    fn toggle_page_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::PageMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let has_name = self.info.reader.as_ref()
                               .map_or(false, |r| r.page_names.contains_key(&self.current_page));

            let mut entries = vec![EntryKind::Command("Name".to_string(), EntryId::SetPageName)];
            if has_name {
                entries.push(EntryKind::Command("Remove Name".to_string(), EntryId::RemovePageName));
            }
            let names = self.info.reader.as_ref()
                            .map(|r| r.page_names.iter()
                                      .map(|(i, s)| EntryKind::Command(s.to_string(), EntryId::GoTo(*i)))
                                      .collect::<Vec<EntryKind>>())
                            .unwrap_or_default();
            if !names.is_empty() {
                entries.push(EntryKind::Separator);
                entries.push(EntryKind::SubMenu("Go To".to_string(), names));
            }

            let page_menu = Menu::new(rect, ViewId::PageMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(page_menu.id(), *page_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(page_menu) as Box<dyn View>);
        }
    }

    fn toggle_margin_cropper_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::MarginCropperMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let current_page = self.current_page;
            let is_split = self.info.reader.as_ref()
                               .and_then(|r| r.cropping_margins
                                              .as_ref().map(CroppingMargins::is_split));

            let mut entries = vec![EntryKind::RadioButton("Any".to_string(),
                                                          EntryId::ApplyCroppings(current_page, PageScheme::Any),
                                                          is_split.is_some() && !is_split.unwrap()),
                                   EntryKind::RadioButton("Even/Odd".to_string(),
                                                          EntryId::ApplyCroppings(current_page, PageScheme::EvenOdd),
                                                          is_split.is_some() && is_split.unwrap())];

            let is_applied = self.info.reader.as_ref()
                                 .map(|r| r.cropping_margins.is_some())
                                 .unwrap_or(false);
            if is_applied {
                entries.extend_from_slice(&[EntryKind::Separator,
                                            EntryKind::Command("Remove".to_string(), EntryId::RemoveCroppings)]);
            }

            let margin_cropper_menu = Menu::new(rect, ViewId::MarginCropperMenu, MenuKind::DropDown, entries, context);
            rq.add(RenderData::new(margin_cropper_menu.id(), *margin_cropper_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(margin_cropper_menu) as Box<dyn View>);
        }
    }

    fn toggle_search_menu(&mut self, rect: Rectangle, enable: Option<bool>, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::SearchMenu) {
            if let Some(true) = enable {
                return;
            }

            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        } else {
            if let Some(false) = enable {
                return;
            }

            let entries = vec![EntryKind::RadioButton("Forward".to_string(),
                                                      EntryId::SearchDirection(LinearDir::Forward),
                                                      self.search_direction == LinearDir::Forward),
                               EntryKind::RadioButton("Backward".to_string(),
                                                      EntryId::SearchDirection(LinearDir::Backward),
                                                      self.search_direction == LinearDir::Backward)];

            let search_menu = Menu::new(rect, ViewId::SearchMenu, MenuKind::Contextual, entries, context);
            rq.add(RenderData::new(search_menu.id(), *search_menu.rect(), UpdateMode::Gui));
            self.children.push(Box::new(search_menu) as Box<dyn View>);
        }
    }

    fn set_font_size(&mut self, font_size: f32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.restyle(TextChange { font_size: Some(font_size), ..Default::default() }, Restyle::Normal, hub, rq, context);
    }

    fn set_text_align(&mut self, text_align: TextAlign, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.restyle(TextChange { text_align: Some(text_align), ..Default::default() }, Restyle::Normal, hub, rq, context);
    }

    fn set_font_family(&mut self, font_family: &str, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.restyle(TextChange { font_family: Some(font_family.to_string()), ..Default::default() }, Restyle::Normal, hub, rq, context);
    }

    fn set_line_height(&mut self, line_height: f32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.restyle(TextChange { line_height: Some(line_height), ..Default::default() }, Restyle::Normal, hub, rq, context);
    }

    fn set_margin_width(&mut self, width: i32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.restyle(TextChange { margin_width: Some(width), ..Default::default() }, Restyle::Normal, hub, rq, context);
    }

    /// Waits a little for the page prefetching threads to let go of the document (they hold it
    /// for a moment after each page update). False if it is still busy.
    fn doc_free(&self, wait: bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while Arc::strong_count(&self.doc) > 1 {
            if !wait || std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        true
    }

    /// Applies a text change in one layout, keeping the word that began the page on screen.
    /// Returns false when the document was busy and nothing changed.
    fn restyle(&mut self, change: TextChange, mode: Restyle, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> bool {
        if !self.doc_free(mode != Restyle::Live) {
            return false;
        }

        // The preset the text matches becomes the one in force, so the change marks it.
        if self.article.is_some() {
            let current = self.current_text(context);
            let s = &mut context.settings.reader;
            if let Some((index, false)) = crate::settings::preset_in_force(&s.text_presets, s.text_preset.as_deref(), &current) {
                s.text_preset = Some(s.text_presets[index].name.clone());
            }
        }

        if let Some(ref mut r) = self.info.reader {
            if let Some(ref v) = change.font_family { r.font_family = Some(v.clone()); }
            if let Some(v) = change.font_size { r.font_size = Some(v); }
            if let Some(v) = change.line_height { r.line_height = Some(v); }
            if let Some(v) = change.text_align { r.text_align = Some(v); }
            if let Some(width) = change.margin_width {
                if self.reflowable {
                    r.margin_width = Some(width);
                } else if width == 0 {
                    r.screen_margin_width = None;
                } else {
                    r.screen_margin_width = Some(width);
                }
            }
        }

        let anchor = anchor_offset(self.text_anchor, self.current_page);
        let content = self.content_rect();
        let (width, height) = (content.width(), content.height());
        if self.reflowable {
            let mut doc = self.doc.lock().unwrap();
            if let Some(ref family) = change.font_family {
                doc.set_font_family(family, family_search_path(family, &context.settings.reader.font_path));
            }
            if let Some(v) = change.text_align { doc.set_text_align(v); }
            if let Some(v) = change.line_height { doc.set_line_height(v); }
            if let Some(v) = change.margin_width { doc.set_margin_width(v); }
            if let Some(v) = change.font_size { doc.layout(width, height, v, CURRENT_DEVICE.dpi); }

            if self.synthetic {
                let offset = anchor.min(doc.pages_count().saturating_sub(1));
                if let Some(location) = doc.resolve_location(Location::Exact(offset)) {
                    self.current_page = location;
                }
            } else if change.font_size.is_some() {
                let ratio = doc.pages_count() / self.pages_count;
                self.pages_count = doc.pages_count();
                self.current_page = (ratio * self.current_page).min(self.pages_count - 1);
            } else {
                self.pages_count = doc.pages_count();
                self.current_page = self.current_page.min(self.pages_count - 1);
            }
        } else if let Some(width) = change.margin_width {
            let next_margin_width = mm_to_px(width as f32, CURRENT_DEVICE.dpi) as i32;
            if self.view_port.zoom_mode == ZoomMode::FitToWidth {
                // Apply the scale change.
                let ratio = (self.rect.width() as i32 - 2 * next_margin_width) as f32 /
                            (self.rect.width() as i32 - 2 * self.view_port.margin_width) as f32;
                self.view_port.page_offset.y = (self.view_port.page_offset.y as f32 * ratio) as i32;
            } else {
                // Keep the center still.
                self.view_port.page_offset += pt!(next_margin_width - self.view_port.margin_width);
            }
            self.view_port.margin_width = next_margin_width;
        }
        if self.synthetic {
            self.text_anchor = Some((anchor, self.current_page));
        }

        self.cache.clear();
        self.text.clear();
        self.show_restyled(mode, hub, rq, context);
        true
    }

    /// Shows the page after a text change: fast while dragging, a full refresh when the drag ends.
    fn show_restyled(&mut self, mode: Restyle, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        match mode {
            Restyle::Live => self.update(Some(UpdateMode::Fast), hub, rq, context),
            Restyle::Release => self.update(Some(UpdateMode::Full), hub, rq, context),
            Restyle::Normal => self.update(None, hub, rq, context),
        }
        if mode != Restyle::Live {
            self.update_tool_bar(rq, context);
            self.update_bottom_bar(rq);
            self.remember_article_style(context);
        }
    }

    fn toggle_bookmark(&mut self, rq: &mut RenderQueue) {
        if let Some(ref mut r) = self.info.reader {
            if !r.bookmarks.insert(self.current_page) {
                r.bookmarks.remove(&self.current_page);
            }
        }
        let dpi = CURRENT_DEVICE.dpi;
        let thickness = scale_by_dpi(3.0, dpi) as u16;
        let radius = mm_to_px(0.4, dpi) as i32 + thickness as i32;
        let center = pt!(self.rect.max.x - 5 * radius,
                         self.rect.min.y + 5 * radius);
        let rect = Rectangle::from_disk(center, radius);
        rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
    }

    fn set_contrast_exponent(&mut self, exponent: f32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(ref mut r) = self.info.reader {
            r.contrast_exponent = Some(exponent);
        }
        self.contrast.exponent = exponent;
        self.update(None, hub, rq, context);
        self.update_tool_bar(rq, context);
    }

    fn set_contrast_gray(&mut self, gray: f32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(ref mut r) = self.info.reader {
            r.contrast_gray = Some(gray);
        }
        self.contrast.gray = gray;
        self.update(None, hub, rq, context);
        self.update_tool_bar(rq, context);
    }

    fn set_zoom_mode(&mut self, zoom_mode: ZoomMode, reset_page_offset: bool, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        if self.view_port.zoom_mode == zoom_mode {
            return;
        }

        if let Some(index) = locate_by_id(self, ViewId::TitleMenu) {
            self.child_mut(index)
                .child_mut(1)
                .downcast_mut::<MenuEntry>().unwrap()
                .set_disabled(zoom_mode != ZoomMode::FitToWidth, rq);
        }

        self.view_port.zoom_mode = zoom_mode;
        if reset_page_offset {
            self.view_port.page_offset = pt!(0, 0);
        }
        self.cache.clear();
        self.update(None, hub, rq, context);
    }

    fn set_scroll_mode(&mut self, scroll_mode: ScrollMode, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        if self.view_port.scroll_mode == scroll_mode || self.view_port.zoom_mode != ZoomMode::FitToWidth {
            return;
        }
        self.view_port.scroll_mode = scroll_mode;
        self.view_port.page_offset = pt!(0, 0);
        self.update(None, hub, rq, context);
    }

    fn crop_margins(&mut self, index: usize, margin: &Margin, hub: &Hub, rq: &mut RenderQueue, context: &Context) {
        if self.view_port.zoom_mode != ZoomMode::FitToPage {
            let Resource { pixmap, frame, .. } = self.cache.get(&index).unwrap();
            let offset = frame.min + self.view_port.page_offset;
            let x_ratio = offset.x as f32 / pixmap.width as f32;
            let y_ratio = offset.y as f32 / pixmap.height as f32;
            let dims = {
                let doc = self.doc.lock().unwrap();
                doc.dims(index).unwrap()
            };
            let scale = scaling_factor(&self.content_rect(), margin, self.view_port.margin_width, dims, self.view_port.zoom_mode);
            if x_ratio >= margin.left && x_ratio <= (1.0 - margin.right) {
                self.view_port.page_offset.x = (scale * (x_ratio - margin.left) * dims.0) as i32;
            } else {
                self.view_port.page_offset.x = 0;
            }
            if y_ratio >= margin.top && y_ratio <= (1.0 - margin.bottom) {
                self.view_port.page_offset.y = (scale * (y_ratio - margin.top) * dims.1) as i32;
            } else {
                self.view_port.page_offset.y = 0;
            }
        }
        if let Some(r) = self.info.reader.as_mut() {
            if r.cropping_margins.is_none() {
                r.cropping_margins = Some(CroppingMargins::Any(Margin::default()));
            }
            for c in r.cropping_margins.iter_mut() {
                *c.margin_mut(index) = margin.clone();
            }
        }
        self.cache.clear();
        self.update(None, hub, rq, context);
    }

    /// Opens the table of contents; choosing an entry jumps there (and Return comes back).
    fn show_toc(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.toggle_bars(Some(false), hub, rq, context);
        let mut doc = self.doc.lock().unwrap();
        if let Some(toc) = self.toc().or_else(|| doc.toc()).filter(|toc| !toc.is_empty()) {
            let chap = doc.chapter(self.current_page, &toc).map(|(c, _)| c.index).or_else(|| {
                // HTML articles: the last heading at or before the page shown.
                fn flat<'a>(toc: &'a [TocEntry], out: &mut Vec<&'a TocEntry>) {
                    for e in toc {
                        out.push(e);
                        flat(&e.children, out);
                    }
                }
                let mut all = Vec::new();
                flat(&toc, &mut all);
                all.into_iter().filter(|e| doc.resolve_location(e.location.clone()).is_some_and(|l| l <= self.current_page)).map(|e| e.index).last()
            });
            let html = toc_as_html(&toc, chap.unwrap_or(usize::MAX));
            let link_uri = doc.chapter(self.current_page, &toc).and_then(|(chap, _)| match chap.location {
                Location::Uri(ref uri) => Some(format!("@{}", uri)),
                Location::Exact(offset) => Some(format!("@{}", offset)),
                _ => None,
            });
            hub.send(Event::OpenHtml(html, link_uri)).ok();
        }
    }

    /// Whether the document has headings enough for a table of contents (articles).
    fn has_contents(&self) -> bool {
        self.doc.lock().ok().and_then(|mut doc| doc.toc()).is_some_and(|toc| toc.len() + toc.iter().map(|e| e.children.len()).sum::<usize>() >= 2)
    }

    fn toc(&self) -> Option<Vec<TocEntry>> {
        let mut index = 0;
        self.info.toc.as_ref()
            .map(|simple_toc| self.toc_aux(simple_toc, &mut index))
    }

    fn toc_aux(&self, simple_toc: &[SimpleTocEntry], index: &mut usize) -> Vec<TocEntry> {
        let mut toc = Vec::new();
        for entry in simple_toc {
            *index += 1;
            match entry {
                SimpleTocEntry::Leaf(title, location) | SimpleTocEntry::Container(title, location, _) => {
                    let current_title = title.clone();
                    let current_location = match location {
                        TocLocation::Uri(uri) if uri.starts_with('\'') => {
                            self.find_page_by_name(&uri[1..])
                                .map(Location::Exact)
                                .unwrap_or_else(|| location.clone().into())
                        },
                        _ => location.clone().into(),
                    };
                    let current_index = *index;
                    let current_children = if let SimpleTocEntry::Container(_, _, children) = entry {
                        self.toc_aux(children, index)
                    } else {
                        Vec::new()
                    };
                    toc.push(TocEntry {
                        title: current_title,
                        location: current_location,
                        index: current_index,
                        children: current_children,
                    });
                },
            }
        }
        toc
    }

    fn find_page_by_name(&self, name: &str) -> Option<usize> {
        self.info.reader.as_ref().and_then(|r| {
            if let Ok(a) = name.parse::<u32>() {
                r.page_names
                 .iter().filter_map(|(i, s)| s.parse::<u32>().ok().map(|b| (b, i)))
                 .filter(|(b, _)| *b <= a)
                 .max_by(|x, y| x.0.cmp(&y.0))
                 .map(|(b, i)| *i + (a - b) as usize)
            } else if let Some(a) = name.chars().next().and_then(|c| c.to_alphabetic_digit()) {
                r.page_names
                 .iter().filter_map(|(i, s)| s.chars().next()
                                              .and_then(|c| c.to_alphabetic_digit())
                                              .map(|c| (c, i)))
                 .filter(|(b, _)| *b <= a)
                 .max_by(|x, y| x.0.cmp(&y.0))
                 .map(|(b, i)| *i + (a - b) as usize)
            } else if let Ok(a) = Roman::from_str(name) {
                r.page_names
                 .iter().filter_map(|(i, s)| Roman::from_str(s).ok().map(|b| (*b, i)))
                 .filter(|(b, _)| *b <= *a)
                 .max_by(|x, y| x.0.cmp(&y.0))
                 .map(|(b, i)| *i + (*a - b) as usize)
            } else {
                None
            }
        })
    }

    fn text_excerpt(&self, sel: [TextLocation; 2]) -> Option<String> {
        let [start, end] = sel;
        let parts = self.text.values().flatten()
                        .filter(|bnd| bnd.location >= start && bnd.location <= end)
                        .map(|bnd| bnd.text.as_str()).collect::<Vec<&str>>();

        if parts.is_empty() {
            return None;
        }

        let ws = word_separator(&self.info.language);
        let mut text = parts[0].to_string();

        for p in &parts[1..] {
            if text.ends_with('\u{00AD}') {
                text.pop();
            } else if !text.ends_with('-') {
                text.push_str(ws);
            }
            text += p;
        }

        Some(text)
    }

    fn selected_text(&self) -> Option<String> {
        self.selection.as_ref().and_then(|sel| self.text_excerpt([sel.start, sel.end]))
    }

    fn text_rect(&self, sel: [TextLocation; 2]) -> Option<Rectangle> {
        let [start, end] = sel;
        let mut result: Option<Rectangle> = None;

        for chunk in &self.chunks {
            if let Some(words) = self.text.get(&chunk.location) {
                for word in words {
                    if word.location >= start && word.location <= end {
                        let Some(rect) = self.visible_bound(chunk, word.rect) else { continue };
                        if let Some(ref mut r) = result {
                            r.absorb(&rect);
                        } else {
                            result = Some(rect);
                        }
                    }
                }
            }
        }

        result
    }

    fn render_results(&self, rq: &mut RenderQueue) {
        for chunk in &self.chunks {
            if let Some(groups) = self.search.as_ref().and_then(|s| s.highlights.get(&chunk.location)) {
                for rects in groups {
                    let mut rect_opt: Option<Rectangle> = None;
                    for rect in rects {
                        let rect = (*rect * chunk.scale).to_rect() - chunk.frame.min + chunk.position;
                        if let Some(ref mut r) = rect_opt {
                            r.absorb(&rect);
                        } else {
                            rect_opt = Some(rect);
                        }
                    }
                    if let Some(rect) = rect_opt {
                        rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                    }
                }
            }
        }
    }

    fn selection_rect(&self) -> Option<Rectangle> {
        self.selection.as_ref().and_then(|sel| self.text_rect([sel.start, sel.end]))
    }

    fn find_annotation_ref(&mut self, sel: [TextLocation; 2]) -> Option<&Annotation> {
        self.info.reader.as_ref()
            .and_then(|r| r.annotations.iter()
                           .find(|a| a.selection[0] == sel[0] && a.selection[1] == sel[1]))
    }

    fn find_annotation_mut(&mut self, sel: [TextLocation; 2]) -> Option<&mut Annotation> {
        self.info.reader.as_mut()
            .and_then(|r| r.annotations.iter_mut()
                           .find(|a| a.selection[0] == sel[0] && a.selection[1] == sel[1]))
    }

    /// Changes how a highlight is drawn, saves it (highlights made on the device) and makes it
    /// the look of the next highlights.
    fn restyle_annotation(&mut self, sel: [TextLocation; 2], style: Option<inoink::highlight::HighlightStyle>, color: Option<inoink::highlight::HighlightColor>, rq: &mut RenderQueue, context: &mut Context) {
        let Some(annot) = self.find_annotation_mut(sel) else { return };
        if matches!(annot.source, AnnotationSource::Inoreader(_)) {
            return;
        }
        annot.style = style.unwrap_or(annot.style);
        annot.color = color.unwrap_or(annot.color);
        let (style, color, source) = (annot.style, annot.color, annot.source.clone());
        if let AnnotationSource::Local(uid) = source {
            let now = inoink::util::now_secs();
            if let Some(store) = context.inoink.store_mut() {
                let _ = store.set_highlight_style(&uid, style, color, now);
            }
        }
        context.settings.inoink.highlight_style = style;
        context.settings.inoink.highlight_color = Some(color);
        self.update_annotations();
        if let Some(rect) = self.text_rect(sel) {
            rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
        }
    }

    fn reseed(&mut self, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate::<TopBar>(self) {
            if let Some(top_bar) = self.child_mut(index).downcast_mut::<TopBar>() {
                top_bar.reseed(rq, context);
            }
        }

        rq.add(RenderData::new(self.id, self.rect, UpdateMode::Gui));
    }

    fn quit(&mut self, context: &mut Context) {
        if let Some(ref mut s) = self.search {
            s.running.store(false, AtomicOrdering::Relaxed);
        }

        if self.ephemeral {
            return;
        }

        if self.article.is_some() {
            self.save_article_position(context);
            return;
        }

        if let Some(ref mut r) = self.info.reader {
            r.current_page = self.current_page;
            r.pages_count = self.pages_count;
            r.finished = self.finished;
            r.dithered = context.fb.dithered();

            if self.view_port.zoom_mode == ZoomMode::FitToPage {
                r.zoom_mode = None;
                r.page_offset = None;
            } else {
                r.zoom_mode = Some(self.view_port.zoom_mode);
                r.page_offset = Some(self.view_port.page_offset);
            }

            if self.view_port.zoom_mode == ZoomMode::FitToWidth {
                r.scroll_mode = Some(self.view_port.scroll_mode);
            } else {
                r.scroll_mode = None;
            }

            r.rotation = Some(CURRENT_DEVICE.to_canonical(context.display.rotation));

            if (self.contrast.exponent - DEFAULT_CONTRAST_EXPONENT).abs() > f32::EPSILON {
                r.contrast_exponent = Some(self.contrast.exponent);
                if (self.contrast.gray - DEFAULT_CONTRAST_GRAY).abs() > f32::EPSILON {
                    r.contrast_gray = Some(self.contrast.gray);
                } else {
                    r.contrast_gray = None;
                }
            } else {
                r.contrast_exponent = None;
                r.contrast_gray = None;
            }
        }
    }

    /// Writes the reading position (text offset plus a short text anchor) to the database.
    fn save_article_position(&mut self, context: &mut Context) {
        let Some(binding) = self.article.clone() else { return };
        let anchor = {
            let mut doc = self.doc.lock().unwrap();
            doc.words(Location::Exact(self.current_page))
               .map(|(words, _)| words.iter().take(2).map(|w| w.text.clone()).collect::<Vec<_>>().join(" "))
               .unwrap_or_default()
        };
        let font_size = self.info.reader.as_ref().and_then(|r| r.font_size);
        if binding.kind == crate::view::inoink::actions::DocKind::Comments {
            if let Some(store) = context.inoink.store_mut() {
                let _ = store.save_comments_position(binding.id, &binding.content_hash, self.current_page as u64, &anchor);
            }
            self.last_checkpoint = std::time::Instant::now();
            self.last_saved_page = self.current_page;
            return;
        }
        let pos = ReadingPosition { content_hash: binding.content_hash, offset: self.current_page as u64, anchor, font_size };
        // How far through the text: the first page is 0, so merely opening does not count as started.
        let start = self.first_location.unwrap_or(0);
        let total = self.pages_count.saturating_sub(start).max(1);
        let percent = (self.current_page.saturating_sub(start) as f32 / total as f32 * 100.0).floor().clamp(0.0, 100.0) as u8;
        if let Some(store) = context.inoink.store_mut() {
            let _ = store.save_position(binding.id, &pos);
            let _ = store.record_local_progress(binding.id, percent);
        }
        self.last_checkpoint = std::time::Instant::now();
        self.last_saved_page = self.current_page;
    }

    /// Saves the position after page turns, at most every few seconds, so an interruption
    /// never loses a whole session.
    fn checkpoint_position(&mut self, context: &mut Context) {
        if self.article.is_some() && self.current_page != self.last_saved_page && self.last_checkpoint.elapsed() >= std::time::Duration::from_secs(4) {
            self.save_article_position(context);
        }
    }

    // ---- InoInk article chrome and actions ------------------------------------------------

    fn article_title(&self, context: &Context) -> String {
        let id = self.article.as_ref().map(|a| a.id);
        id.and_then(|id| context.inoink.store().and_then(|s| s.article_record(id).ok().flatten())).map(|r| r.title).unwrap_or_default()
    }

    fn toggle_article_bar(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let old_footer = self.footer_rect();
        if let Some(index) = locate::<ArticleBar>(self) {
            if let Some(true) = enable {
                return;
            }
            let mut rect = *self.child(index).rect();
            rect.absorb(self.child(index + 1).rect());
            self.children.drain(index..=index + 1);
            rq.add(RenderData::expose(rect, UpdateMode::Gui));
        } else {
            if let Some(false) = enable {
                return;
            }
            let Some((bar, separator)) = self.article_bar(self.rect, context) else { return };
            rq.add(RenderData::new(bar.id(), *bar.rect(), UpdateMode::Gui));
            rq.add(RenderData::new(separator.id(), *separator.rect(), UpdateMode::Gui));
            self.children.insert(0, Box::new(bar) as Box<dyn View>);
            self.children.insert(1, Box::new(separator) as Box<dyn View>);
        }
        let visible = self.article_bars_visible();
        let new_footer = self.footer_rect();
        let dy = new_footer.min.y - old_footer.min.y;
        let start = self.bottom_chrome_start();
        for child in self.children.iter_mut().skip(start) {
            if child.is::<Filler>() || child.is::<SearchBar>() || child.is::<ResultsBar>() || child.is::<Keyboard>() {
                let old = *child.rect();
                child.resize(old + pt!(0, dy), hub, rq, context);
                if child.is::<Keyboard>() {
                    context.kb_rect = *child.rect();
                }
                let mut dirty = old;
                dirty.absorb(child.rect());
                rq.add(RenderData::expose(dirty, UpdateMode::Gui));
            }
        }
        if let Some(index) = locate_by_id(self, ViewId::TextPanel) {
            let old = *self.child(index).rect();
            let panel = crate::view::inoink::text_panel::TextPanel::new(
                Self::text_panel_rect(self.interaction_content_rect()), self.text_state(context), &context.settings.reader);
            let mut dirty = old;
            dirty.absorb(panel.rect());
            self.children[index] = Box::new(panel);
            rq.add(RenderData::expose(dirty, UpdateMode::Gui));
        }
        if let Some(index) = locate_by_id(self, ViewId::ArticleFooter) {
            self.child_mut(index).downcast_mut::<ArticleFooter>().unwrap().set_controls(visible, new_footer);
            let mut dirty = old_footer;
            dirty.absorb(&new_footer);
            rq.add(RenderData::expose(dirty, UpdateMode::Gui));
        }
    }

    fn article_bar(&self, rect: Rectangle, context: &mut Context) -> Option<(ArticleBar, Filler)> {
        let dpi = CURRENT_DEVICE.dpi;
        let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
        let (small_thickness, big_thickness) = halves(thickness);
        let small_height = scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32;
        let bar_rect = rect![rect.min.x, rect.min.y, rect.max.x, rect.min.y + small_height - small_thickness];
        let bar = if let Some(url) = &self.web {
            ArticleBar::for_web(bar_rect, crate::view::inoink::actions::link_host(url))
        } else {
            let id = self.article.as_ref()?.id;
            let starred = context.inoink.store().and_then(|s| s.effective(id, &inoink::model::Membership::Starred).ok()).unwrap_or(false);
            let title = self.article_title(context);
            let switch = self.article.as_ref().and_then(|a| {
                let row = context.inoink.store().and_then(|s| s.discussion(id).ok().flatten())?;
                Some((a.kind, if row.fetched == 0 { None } else { Some(row.comment_count) }))
            });
            ArticleBar::new(bar_rect, id, title, starred, switch, context)
        };
        let separator = Filler::new(rect![rect.min.x, rect.min.y + small_height - small_thickness, rect.max.x, rect.min.y + small_height + big_thickness], BLACK);
        Some((bar, separator))
    }

    fn resize_inoink_chrome(&mut self, rect: Rectangle, _old_content: Rectangle, content: Rectangle, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::text_panel::TextPanel;

        self.children.retain(|child| !child.is::<Menu>());
        if let Some(index) = locate::<ArticleBar>(self) {
            if let Some((bar, separator)) = self.article_bar(rect, context) {
                self.children[index] = Box::new(bar);
                self.children[index + 1] = Box::new(separator);
            }
        }
        let new_footer = self.footer_rect_for(rect);
        let mut interaction = content;
        interaction.max.y = interaction.max.y.min(new_footer.min.y);
        if let Some(index) = locate_by_id(self, ViewId::TextPanel) {
            let panel = TextPanel::new(Self::text_panel_rect(interaction), self.text_state(context), &context.settings.reader);
            self.children[index] = Box::new(panel);
        }
        // Rotation replaces the sliders, so any in-flight drag no longer owns the page.
        self.live_text = None;
        let bottom_start = self.bottom_chrome_start();
        let old_interaction = self.interaction_content_rect();
        let dy = interaction.max.y - old_interaction.max.y;
        let keyboard_index = locate::<Keyboard>(self);
        let mut dy_above_keyboard = dy;
        if let Some(i) = keyboard_index {
            // Reset the nominal height, then let the keyboard fit its keys to the width.
            let dpi = CURRENT_DEVICE.dpi;
            let height = 3 * scale_by_dpi(BIG_BAR_HEIGHT, dpi) as i32 - scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let child = &mut self.children[i];
            let old = *child.rect();
            child.resize(rect![rect.min.x, old.max.y + dy - height, rect.max.x, old.max.y + dy], hub, rq, context);
            context.kb_rect = *child.rect();
            dy_above_keyboard = child.rect().min.y - old.min.y;
        }
        for (i, child) in self.children.iter_mut().enumerate().skip(bottom_start) {
            if child.is::<ArticleFooter>() {
                child.resize(new_footer, hub, rq, context);
            } else if child.is::<Filler>() || child.is::<SearchBar>() || child.is::<ResultsBar>() {
                let dy = if keyboard_index.is_some_and(|k| i < k) { dy_above_keyboard } else { dy };
                let old = *child.rect();
                child.resize(rect![rect.min.x, old.min.y + dy, rect.max.x, old.max.y + dy], hub, rq, context);
            } else if !child.is::<Keyboard>() && !child.is::<TextPanel>() {
                child.resize(rect, hub, rq, context);
            }
        }
    }

    fn footer_status(&self, context: &Context) -> FooterStatus {
        let Some(binding) = self.article.as_ref() else {
            let primary = self.page_pos.map_or_else(|| "Page 1".to_string(), |(p, n)| format!("Page {} of {n}", p + 1));
            let progress = self.page_pos.map(|(p, n)| (p, n, (p + 1) as f32 / n.max(1) as f32));
            return FooterStatus { primary, progress, ..FooterStatus::default() };
        };
        let pct = (self.progress * 100.0).round() as usize;
        let mut primary = format!("{pct}%");
        let is_article = self.is_article();
        let queue = if is_article {
            let words = context.inoink.store().and_then(|s| s.words(binding.id).ok()).unwrap_or(0);
            if words > 0 {
                let time = inoink::content::format_time_left((words as f32 * (1.0 - pct as f32 / 100.0)) as u32);
                primary.push_str(&format!(" · {time}"));
            }
            context.inoink.queue.as_ref().and_then(|q| {
                q.position(binding.id).map(|(i, n)| (q.label.clone(), format!("{i} of {n}")))
            })
        } else {
            None
        };
        let (current, total) = self.page_pos.unwrap_or_default();
        FooterStatus {
            primary,
            queue,
            progress: Some((current, total, self.progress)),
            previous: is_article && self.queue_titles.0.is_some(),
            next: is_article && self.queue_titles.1.is_some(),
            titles: self.footer_options.neighbor_titles.then(|| self.queue_titles.clone()),
        }
    }

    /// Returns the dirty footer if its rendered status changed.
    fn refresh_footer(&mut self, context: &Context) -> Option<(Id, Rectangle)> {
        let status = self.footer_status(context);
        if let Some(index) = locate_by_id(self, ViewId::ArticleFooter) {
            let footer = self.child_mut(index).downcast_mut::<ArticleFooter>().unwrap();
            return footer.update(status).then(|| (footer.id(), *footer.rect()));
        }
        let footer = ArticleFooter::new(self.footer_rect(), self.is_article(), self.article_bars_visible(), status);
        let dirty = (footer.id(), *footer.rect());
        self.children.insert(0, Box::new(footer));
        Some(dirty)
    }

    fn toggle_article_menu(&mut self, rect: Rectangle, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::actions::{ArticleAction, InoInkEntry};
        if let Some(index) = locate_by_id(self, ViewId::ArticleMenu) {
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
            return;
        }
        let Some(id) = self.article.as_ref().map(|a| a.id) else { return };
        let (read, labels, known) = match context.inoink.store() {
            Some(s) => (
                s.effective(id, &inoink::model::Membership::Read).unwrap_or(false),
                s.effective_labels(id).unwrap_or_default(),
                s.tags().unwrap_or_default().into_iter().filter(|t| t.kind == "tag").filter_map(|t| t.id.strip_prefix("user/-/label/").map(String::from)).collect::<Vec<_>>(),
            ),
            None => (false, vec![], vec![]),
        };
        let act = |a: ArticleAction| EntryId::InoInk(InoInkEntry::Article(a));
        let mut tag_entries: Vec<EntryKind> = labels.iter().map(|l| EntryKind::CheckBox(l.clone(), act(ArticleAction::RemoveTag(l.clone())), true)).collect();
        for k in known.iter().filter(|k| !labels.contains(k)) {
            tag_entries.push(EntryKind::CheckBox(k.clone(), act(ArticleAction::AddTag(k.clone())), false));
        }
        tag_entries.push(EntryKind::Separator);
        tag_entries.push(EntryKind::Command("New tag...".to_string(), EntryId::InoInk(InoInkEntry::PromptNewTag)));
        let entries = vec![
            EntryKind::Command(if read { "Mark unread" } else { "Mark read" }.to_string(), act(ArticleAction::ToggleRead)),
            EntryKind::SubMenu("Tags".to_string(), tag_entries),
            EntryKind::Separator,
            EntryKind::Command("Send to Karakeep".to_string(), EntryId::InoInk(InoInkEntry::ShareArticle)),
            EntryKind::Command("Show QR code".to_string(), EntryId::InoInk(InoInkEntry::QrArticle)),
            EntryKind::SubMenu("Export highlights".to_string(), vec![
                EntryKind::Command("Markdown".to_string(), EntryId::InoInk(InoInkEntry::ExportHighlights(inoink::highlight::ExportFormat::Markdown))),
                EntryKind::Command("HTML".to_string(), EntryId::InoInk(InoInkEntry::ExportHighlights(inoink::highlight::ExportFormat::Html))),
            ]),
            EntryKind::Separator,
            EntryKind::Command("Details".to_string(), EntryId::InoInk(InoInkEntry::OpenDetails(id))),
            EntryKind::Command("Load original page".to_string(), act(ArticleAction::LoadOriginal)),
        ];
        let mut entries = entries;
        if self.might_rotate() {
            // After Tags: high in the menu, never behind More.
            entries.insert(2, crate::view::inoink::manage::rotation_menu(context, false));
        }
        if self.has_contents() {
            // Before Details: the article's headings.
            let at = entries.len() - 2;
            entries.insert(at, EntryKind::Command("Contents".to_string(), EntryId::InoInk(InoInkEntry::Contents)));
        }
        if context.inoink.store().and_then(|s| s.discussion(id).ok().flatten()).is_some() {
            entries.push(EntryKind::Command("Refresh comments".to_string(), act(ArticleAction::RefreshComments)));
        }
        let menu = Menu::new(rect, ViewId::ArticleMenu, MenuKind::DropDown, entries, context);
        rq.add(RenderData::new(menu.id(), *menu.rect(), UpdateMode::Gui));
        self.children.push(Box::new(menu) as Box<dyn View>);
    }

    fn toggle_text_panel(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::text_panel::TextPanel;
        if let Some(index) = locate_by_id(self, ViewId::TextPanel) {
            if let Some(true) = enable {
                return;
            }
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
            return;
        }
        if let Some(false) = enable {
            return;
        }
        if let Some(index) = locate_by_id(self, ViewId::ArticleMenu) {
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        }
        self.toggle_article_bar(Some(false), hub, rq, context);
        let state = self.text_state(context);
        // The cards and the font row show each family in its own face.
        let families: Vec<String> = state.presets.iter().map(|p| p.font_family.clone())
                                         .chain(std::iter::once(state.text.font_family.clone())).collect();
        context.fonts.load_reading_faces(families.iter().map(String::as_str), &context.settings.reader.font_path);
        let panel = TextPanel::new(Self::text_panel_rect(self.interaction_content_rect()), state, &context.settings.reader);
        rq.add(RenderData::new(panel.id(), *panel.rect(), UpdateMode::Gui));
        // The panel closes on outside taps, but the persistent footer stays usable.
        // Menus and prompts opened on top of both still get first refusal.
        let index = locate_by_id(self, ViewId::ArticleFooter).unwrap_or(self.children.len());
        self.children.insert(index, Box::new(panel));
    }

    fn text_panel_rect(content: Rectangle) -> Rectangle {
        let height = crate::view::inoink::text_panel::panel_height(CURRENT_DEVICE.dpi);
        rect![content.min.x, (content.max.y - height).max(content.min.y), content.max.x, content.max.y]
    }

    /// Queues a live reflow for a dragged slider's value (see `LiveText`).
    fn queue_live_text(&mut self, id: SliderId, value: f32, hub: &Hub) {
        if let Some(live) = self.live_text.as_mut() {
            live.pending = Some((id, value));
            schedule_live_tick(live, hub);
        }
    }

    fn live_text_tick(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let Some(live) = self.live_text.as_mut() else { return };
        live.tick_due = false;
        let Some((id, value)) = live.pending.take() else { return };
        let change = TextChange::from_slider(id, value);
        if self.text_unchanged(&change, context) {
            return;
        }
        let done = self.restyle(change, Restyle::Live, hub, rq, context);
        if let Some(live) = self.live_text.as_mut() {
            if done {
                live.last_reflow = Some(std::time::Instant::now());
            } else if live.pending.is_none() {
                // The document was busy: try again shortly.
                live.pending = Some((id, value));
                live.last_reflow = Some(std::time::Instant::now());
                schedule_live_tick(live, hub);
            }
        }
    }

    /// Whether a change would leave the article's text as it is.
    fn text_unchanged(&self, change: &TextChange, context: &Context) -> bool {
        let cur = self.current_text(context);
        let margin = self.info.reader.as_ref().and_then(|r| r.margin_width).unwrap_or(context.settings.reader.margin_width);
        change.font_family.as_ref().is_none_or(|v| *v == cur.font_family) &&
        change.font_size.is_none_or(|v| (v - cur.font_size).abs() < 0.01) &&
        change.line_height.is_none_or(|v| (v - cur.line_height).abs() < 0.01) &&
        change.text_align.is_none_or(|v| v == cur.text_align) &&
        change.margin_width.is_none_or(|v| v == margin)
    }

    fn text_preset_action(&mut self, action: crate::view::inoink::text_panel::PresetAction, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::text_panel::PresetAction;
        match action {
            PresetAction::Apply(index) => {
                let Some(p) = context.settings.reader.text_presets.get(index).cloned() else { return };
                context.settings.reader.text_preset = Some(p.name.clone());
                let cur = self.current_text(context);
                let change = TextChange {
                    font_family: (p.font_family != cur.font_family).then(|| p.font_family.clone()),
                    font_size: Some(p.font_size),
                    line_height: Some(p.line_height),
                    text_align: Some(p.text_align),
                    margin_width: None,
                };
                if self.text_unchanged(&change, context) {
                    save_reader_settings(context);
                    self.update_tool_bar(rq, context);
                } else {
                    context.fonts.load_reading_faces([p.font_family.as_str()], &context.settings.reader.font_path);
                    self.restyle(change, Restyle::Normal, hub, rq, context);
                }
            },
            PresetAction::SaveNew => {
                self.toggle_preset_name_prompt(Some(true), hub, rq, context);
            },
            PresetAction::Update => {
                let state = self.text_state(context);
                if let Some((index, true)) = state.in_force() {
                    let name = state.presets[index].name.clone();
                    context.settings.reader.text_presets[index] = crate::settings::TextPreset { name: name.clone(), ..state.text };
                    context.settings.reader.text_preset = Some(name);
                    save_reader_settings(context);
                    self.update_tool_bar(rq, context);
                }
            },
            PresetAction::Hold(index, rect) => {
                if let Some(index_menu) = locate_by_id(self, ViewId::TextPresetMenu) {
                    rq.add(RenderData::expose(*self.child(index_menu).rect(), UpdateMode::Gui));
                    self.children.remove(index_menu);
                }
                let Some(p) = context.settings.reader.text_presets.get(index) else { return };
                let entries = vec![EntryKind::Command(format!("Delete \u{201c}{}\u{201d}", p.name), EntryId::DeleteTextPreset(index))];
                let menu = Menu::new(rect, ViewId::TextPresetMenu, MenuKind::Contextual, entries, context);
                rq.add(RenderData::new(menu.id(), *menu.rect(), UpdateMode::Gui));
                self.children.push(Box::new(menu) as Box<dyn View>);
            },
        }
    }

    fn toggle_preset_name_prompt(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::TextPresetName) {
            if let Some(true) = enable {
                return;
            }
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
            if self.focus == Some(ViewId::TextPresetNameInput) {
                self.toggle_keyboard(false, None, hub, rq, context);
            }
        } else {
            if let Some(false) = enable {
                return;
            }
            let suggestion = crate::settings::suggest_preset_name(&context.settings.reader.text_presets, &self.current_text(context));
            let mut input = NamedInput::new("Preset name".to_string(), ViewId::TextPresetName, ViewId::TextPresetNameInput, 16, context);
            input.set_text(&suggestion, rq, context);
            rq.add(RenderData::new(input.id(), *input.rect(), UpdateMode::Gui));
            hub.send(Event::Focus(Some(ViewId::TextPresetNameInput))).ok();
            self.children.push(Box::new(input) as Box<dyn View>);
        }
    }

    /// Saves the current text as a new preset, first in the list, and makes it the one in force.
    fn save_new_preset(&mut self, name: &str, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if crate::settings::find_preset(&context.settings.reader.text_presets, name).is_some() {
            self.notify(&format!("There is already a preset named {name}"), hub, rq, context);
            return;
        }
        let preset = crate::settings::TextPreset { name: name.to_string(), ..self.current_text(context) };
        context.settings.reader.text_presets.insert(0, preset);
        context.settings.reader.text_preset = Some(name.to_string());
        save_reader_settings(context);
        self.update_tool_bar(rq, context);
    }

    /// The current text (font, size, line spacing, alignment) as an unnamed preset.
    fn current_text(&self, context: &Context) -> crate::settings::TextPreset {
        let s = &context.settings.reader;
        let r = self.info.reader.as_ref();
        crate::settings::TextPreset {
            name: String::new(),
            font_family: r.and_then(|r| r.font_family.clone()).unwrap_or_else(|| s.font_family.clone()),
            font_size: r.and_then(|r| r.font_size).unwrap_or(s.font_size),
            line_height: r.and_then(|r| r.line_height).unwrap_or(s.line_height),
            text_align: r.and_then(|r| r.text_align).unwrap_or(s.text_align),
        }
    }

    fn text_state(&self, context: &Context) -> crate::view::inoink::text_panel::TextState {
        let s = &context.settings.reader;
        crate::view::inoink::text_panel::TextState {
            text: self.current_text(context),
            margin: self.info.reader.as_ref().and_then(|r| r.margin_width).unwrap_or(s.margin_width),
            presets: s.text_presets.clone(),
            chosen: s.text_preset.clone(),
        }
    }

    /// One reading style for every article: copies the current choices into the settings.
    fn remember_article_style(&self, context: &mut Context) {
        if self.article.is_none() {
            return;
        }
        if let Some(r) = self.info.reader.as_ref() {
            let s = &mut context.settings.reader;
            if let Some(v) = r.font_size { s.font_size = v; }
            if let Some(v) = r.margin_width { s.margin_width = v; }
            if let Some(v) = r.line_height { s.line_height = v; }
            if let Some(v) = r.font_family.clone() { s.font_family = v; }
            if let Some(v) = r.text_align { s.text_align = v; }
        }
        save_reader_settings(context);
    }

    fn toggle_tag_prompt(&mut self, enable: Option<bool>, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::PromptDialog) {
            if let Some(true) = enable {
                return;
            }
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
            if self.focus == Some(ViewId::PromptInput) {
                self.toggle_keyboard(false, None, hub, rq, context);
            }
        } else {
            if let Some(false) = enable {
                return;
            }
            let input = NamedInput::new("New tag".to_string(), ViewId::PromptDialog, ViewId::PromptInput, 16, context);
            rq.add(RenderData::new(input.id(), *input.rect(), UpdateMode::Gui));
            hub.send(Event::Focus(Some(ViewId::PromptInput))).ok();
            self.children.push(Box::new(input) as Box<dyn View>);
        }
    }

    fn notify(&mut self, text: &str, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        show_notification(self, text.to_string(), hub, rq, context);
    }

    fn run_article_action(&mut self, action: &crate::view::inoink::actions::ArticleAction, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::article_bar::ArticleBar;
        let Some(id) = self.article.as_ref().map(|a| a.id) else { return };
        match crate::view::inoink::actions::apply_article_action(context, id, action) {
            Ok(outcome) => {
                if let Some(index) = locate::<ArticleBar>(self) {
                    let starred = context.inoink.store().and_then(|s| s.effective(id, &inoink::model::Membership::Starred).ok()).unwrap_or(false);
                    if let Some(bar) = self.child_mut(index).downcast_mut::<ArticleBar>() {
                        bar.set_starred(starred, rq);
                    }
                }
                if let Some(m) = outcome.message {
                    if outcome.close {
                        context.inoink.notice = Some(m);
                    } else {
                        self.notify(&m, hub, rq, context);
                    }
                }
                if outcome.close {
                    // Back sent through the hub bypasses this view, so settle first.
                    self.quit(context);
                    if let Some(a) = self.article.clone() {
                        crate::view::inoink::actions::release_article(context, a.id, a.version);
                    }
                    hub.send(Event::Back).ok();
                }
            }
            Err(m) => self.notify(&m, hub, rq, context),
        }
    }

    // ---- InoInk article input: tap zones, links, the end card ------------------------------

    /// The link nearest to `pt`, if one is close enough.
    fn link_at(&self, pt: Point) -> Option<BoundedText> {
        let mut nearest = None;
        let mut dmin = u32::MAX;
        let dmax = (scale_by_dpi(RECT_DIST_JITTER, CURRENT_DEVICE.dpi) as i32).pow(2) as u32;
        for chunk in &self.chunks {
            let (links, _) = self.doc.lock().ok().and_then(|mut doc| doc.links(Location::Exact(chunk.location))).unwrap_or((Vec::new(), 0));
            for link in links {
                let Some(rect) = self.visible_bound(chunk, link.rect) else { continue };
                let d = pt.rdist2(&rect);
                if d < dmax && d < dmin {
                    dmin = d;
                    nearest = Some(link.clone());
                }
            }
        }
        nearest
    }

    fn follow_link(&mut self, link: &BoundedText, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let loc = {
            let mut doc = self.doc.lock().unwrap();
            doc.resolve_location(Location::LocalUri(self.current_page, link.text.clone()))
        };
        if let Some(location) = loc {
            if link.text.starts_with("#inoink-t") {
                // The comments' Skip to the next thread is reading on, not a jump to return from.
                self.go_to_page(location, false, hub, rq, context);
            } else {
                hub.send(Event::GoTo(location)).ok();
            }
        } else if link.text == inoink::content::discussion::COMMENTS_SCHEME || link.text == inoink::content::discussion::ARTICLE_SCHEME {
            let kind = if link.text == inoink::content::discussion::COMMENTS_SCHEME { crate::view::inoink::actions::DocKind::Comments } else { crate::view::inoink::actions::DocKind::Article };
            self.switch_document(kind, hub, context);
        } else if let Some(name) = link.text.strip_prefix(inoink::content::RETRY_SCHEME) {
            hub.send(Event::RetryImage(name.to_string())).ok();
        } else if link.text.starts_with("https:") || link.text.starts_with("http:") {
            hub.send(Event::OpenWebPage(link.text.clone())).ok();
        } else {
            eprintln!("Can't resolve URI: {}.", link.text);
        }
    }

    fn toggle_link_menu(&mut self, url: String, offer_open: bool, rect: Rectangle, rq: &mut RenderQueue, context: &mut Context) {
        if let Some(index) = locate_by_id(self, ViewId::LinkMenu) {
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
            return;
        }
        let mut entries = crate::view::inoink::actions::link_menu_entries(&url, offer_open);
        // The loaded page's own menu (not a held link's) also turns the screen.
        if !offer_open && self.web.is_some() && self.might_rotate() {
            entries.push(crate::view::inoink::manage::rotation_menu(context, false));
        }
        let menu = Menu::new(rect, ViewId::LinkMenu, MenuKind::Contextual, entries, context);
        rq.add(RenderData::new(menu.id(), *menu.rect(), UpdateMode::Gui));
        self.children.push(Box::new(menu) as Box<dyn View>);
    }

    fn show_qr(&mut self, url: &str, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        match crate::view::inoink::qr_view::QrView::new(self.rect, url) {
            Some(qr) => {
                rq.add(RenderData::new(qr.id(), *qr.rect(), UpdateMode::Full));
                self.children.push(Box::new(qr) as Box<dyn View>);
            }
            None => self.notify("This address is too long for a QR code", hub, rq, context),
        }
    }

    /// The address of the open article.
    fn article_url(&self, context: &Context) -> Option<String> {
        let id = self.article.as_ref()?.id;
        context.inoink.store()?.article_record(id).ok().flatten().map(|r| r.canonical_url).filter(|u| !u.is_empty())
    }

    /// Whether an article change must wait: one was just requested (2 s), or the download of one
    /// is still running (up to 10 s; after that it is given up so navigation never stays blocked).
    fn nav_blocked(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> bool {
        if self.article_nav_at.map_or(false, |t| t.elapsed() < std::time::Duration::from_secs(2)) {
            return true;
        }
        if context.inoink.opening.is_some() {
            if context.inoink.opening_at.map_or(false, |t| t.elapsed() < std::time::Duration::from_secs(10)) {
                self.notify("Still downloading the article", hub, rq, context);
                return true;
            }
            context.inoink.opening = None;
            context.inoink.opening_at = None;
        }
        false
    }

    /// The title shown in the top margin of the current page, if any.
    pub fn running_header(&self) -> Option<String> {
        if Some(self.current_page) == self.first_location {
            return None;
        }
        if !self.thread_starts.is_empty() {
            let k = self.thread_starts.iter().filter(|&&s| s <= self.current_page).count();
            return (k > 0).then(|| format!("Thread {k} of {}", self.thread_starts.len()));
        }
        self.running_header.clone()
    }

    /// What Return goes back to: the page before the last jump, else the other document.
    fn compute_return_label(&self) -> Option<String> {
        use crate::view::inoink::actions::DocKind;
        if let Some(&location) = self.history.back() {
            let page = self.doc.lock().ok().and_then(|mut doc| doc.page_position(location)).map(|(p, _)| p + 1);
            return Some(page.map_or_else(|| "Return".to_string(), |p| format!("Return to page {p}")));
        }
        self.doc_return.map(|kind| match kind {
            DocKind::Article => "Return to the article".to_string(),
            DocKind::Comments => "Return to the comments".to_string(),
        })
    }

    /// The location of the page shown (a text offset in articles).
    pub fn location(&self) -> usize {
        self.current_page
    }

    /// The page shown (0-based) and page count for an InoInk reader.
    pub fn page_position(&self) -> Option<(usize, usize)> {
        self.page_pos
    }

    /// The Return label, while a jump can be undone.
    pub fn return_label(&self) -> Option<&str> {
        self.return_label.as_deref()
    }

    /// Where Return is shown and tapped: the top margin, in place of the running header.
    pub fn return_rect(&self) -> Option<Rectangle> {
        self.article.as_ref()?;
        self.return_label.as_ref()?;
        let dpi = CURRENT_DEVICE.dpi;
        let w = self.rect.width() as i32;
        Some(rect![self.rect.min.x + w / 6, self.rect.min.y, self.rect.max.x - w / 6, self.rect.min.y + scale_by_dpi(76.0, dpi) as i32])
    }

    /// Goes back to where the last jump left: the page, or the other document.
    fn take_return(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if !self.history.is_empty() {
            self.go_to_last_page(hub, rq, context);
            return;
        }
        if let (Some(kind), Some(id)) = (self.doc_return.take(), self.article.as_ref().map(|a| a.id)) {
            // Going back is not a new jump: the other document gets no Return of its own.
            context.inoink.doc_return = None;
            hub.send(Event::ShowDocument(id, kind)).ok();
        }
    }

    /// Opens the article's other document (article or comments); it can return here.
    fn switch_document(&mut self, kind: crate::view::inoink::actions::DocKind, hub: &Hub, context: &mut Context) {
        let Some(a) = self.article.as_ref() else { return };
        if a.kind != kind {
            context.inoink.doc_return = Some((a.id, a.kind));
        }
        hub.send(Event::ShowDocument(a.id, kind)).ok();
    }

    /// Return as a pill in the top margin: "< Return to page 3".
    fn render_return(&self, fb: &mut dyn Framebuffer, clip: &Rectangle, fonts: &mut Fonts) -> bool {
        let (Some(label), Some(area)) = (self.return_label.as_ref(), self.return_rect()) else { return false };
        if !area.overlaps(clip) {
            return true;
        }
        let dpi = CURRENT_DEVICE.dpi;
        let font = crate::font::font_from_style(fonts, &crate::font::NORMAL_STYLE, dpi);
        let x_height = font.x_heights.0 as i32;
        let pad = scale_by_dpi(26.0, dpi) as i32;
        let gap = scale_by_dpi(10.0, dpi) as i32;
        let arrow = crate::view::icon::ICONS_PIXMAPS.get("angle-left-small");
        let arrow_w = arrow.map_or(0, |p| p.width as i32 + gap);
        let plan = font.plan(label, Some((area.width() as i32 - 2 * pad - arrow_w).max(0)), None);
        let w = plan.width + arrow_w + 2 * pad;
        let h = scale_by_dpi(48.0, dpi) as i32;
        let cy = self.rect.min.y + scale_by_dpi(40.0, dpi) as i32;
        let x0 = area.min.x + (area.width() as i32 - w) / 2;
        let pill = rect![x0, cy - h / 2, x0 + w, cy - h / 2 + h];
        let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as u16;
        fb.draw_rounded_rectangle_with_border(&pill, &CornerSpec::Uniform(h / 2), &BorderSpec { thickness, color: BLACK }, &WHITE);
        let mut x = pill.min.x + pad;
        if let Some(p) = arrow {
            fb.draw_blended_pixmap(p, pt!(x, cy - p.height as i32 / 2), BLACK);
            x += p.width as i32 + gap;
        }
        font.render(fb, BLACK, &plan, pt!(x, cy + x_height / 2));
        true
    }

    /// The article's title in the top margin of every page, like a book's running header: it
    /// covers no text and needs no dismissing. Return takes its place while there is a jump to undo.
    fn render_running_header(&self, fb: &mut dyn Framebuffer, clip: &Rectangle, fonts: &mut Fonts) {
        if self.render_return(fb, clip, fonts) {
            return;
        }
        let Some(title) = self.running_header() else { return };
        let dpi = CURRENT_DEVICE.dpi;
        let pad = self.rect.width() as i32 / 12;
        let y = self.rect.min.y + scale_by_dpi(40.0, dpi) as i32;
        let band = rect![self.rect.min.x, self.rect.min.y, self.rect.max.x, y + scale_by_dpi(16.0, dpi) as i32];
        if !band.overlaps(clip) {
            return;
        }
        let font = crate::font::font_from_style(fonts, &crate::font::NORMAL_STYLE, dpi);
        let x_height = font.x_heights.0 as i32;
        let plan = font.plan(&title, Some((self.rect.width() as i32 - 2 * pad).max(0)), None);
        let x = self.rect.min.x + (self.rect.width() as i32 - plan.width) / 2;
        font.render(fb, BLACK, &plan, pt!(x, y + x_height / 2));
    }

    /// The article shown, how far it is read (0 to 1) and its first pictures, for its sleep cover.
    /// `None` for comments, linked pages and other documents.
    pub fn sleep_article(&self) -> Option<(ArticleId, f32, &[String])> {
        if !self.is_article() {
            return None;
        }
        let id = self.article.as_ref()?.id;
        Some((id, self.progress.clamp(0.0, 1.0), &self.cover_sources))
    }

    fn is_article(&self) -> bool {
        self.article.as_ref().map(|a| a.kind) == Some(crate::view::inoink::actions::DocKind::Article)
    }

    /// Leaves the article for the list.
    fn close_article(&mut self, hub: &Hub, context: &mut Context) {
        let Some(binding) = self.article.clone() else { return };
        self.quit(context);
        crate::view::inoink::actions::release_article(context, binding.id, binding.version);
        hub.send(Event::Back).ok();
    }

    /// The end-of-article popup (paging past the last page).
    fn show_article_end(&mut self, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::article_end::ArticleEnd;
        let Some(id) = self.article.as_ref().map(|a| a.id) else { return };
        if locate_by_id(self, ViewId::ArticleEnd).is_some() {
            return;
        }
        let flag = |m: inoink::model::Membership| context.inoink.store().and_then(|s| s.effective(id, &m).ok()).unwrap_or(false);
        let starred = flag(inoink::model::Membership::Starred);
        let read = flag(inoink::model::Membership::Read);
        // Paging past the end: finished.
        if let Some(store) = context.inoink.store_mut() {
            let _ = store.record_local_progress(id, 100);
        }
        let popup = ArticleEnd::new(self.rect, starred, read, context.inoink.end_archive(), self.queue_titles.1.clone(), context);
        rq.add(RenderData::new(popup.id(), *popup.rect(), UpdateMode::Gui));
        self.children.push(Box::new(popup) as Box<dyn View>);
    }

    fn close_article_end(&mut self, rq: &mut RenderQueue) {
        while let Some(index) = locate_by_id(self, ViewId::ArticleEnd) {
            rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
            self.children.remove(index);
        }
    }

    /// Applies a choice of the end-of-article popup.
    fn end_choice(&mut self, choice: crate::view::inoink::actions::EndChoice, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        use crate::view::inoink::actions::{apply_article_action, ArticleAction, EndChoice, EndState};
        self.close_article_end(rq);
        let Some(id) = self.article.as_ref().map(|a| a.id) else { return };
        let (state, onward) = match choice {
            EndChoice::Continue(s) => (s, true),
            EndChoice::BackToList(s) => (s, false),
        };
        let starred = context.inoink.store().and_then(|s| s.effective(id, &inoink::model::Membership::Starred).ok()).unwrap_or(false);
        if starred {
            context.inoink.set_end_archive(state == EndState::Archive);
        }
        let action = match state {
            EndState::MarkRead => Some(ArticleAction::MarkRead),
            EndState::Archive => Some(ArticleAction::Archive),
            EndState::Leave => None,
        };
        // Not run_article_action: Done would close the reader whatever the choice.
        if let Some(action) = action {
            if let Err(m) = apply_article_action(context, id, &action) {
                return self.notify(&m, hub, rq, context);
            }
        }
        if onward {
            self.go_to_article(CycleDir::Next, hub, rq, context);
        } else {
            self.close_article(hub, context);
        }
    }

    /// The next or previous article of the list (swipe up/down, holding a page button, paging
    /// past either end, the footer's chevrons, the end popup). The article left keeps its read state; its position is
    /// saved when the reader is replaced.
    fn go_to_article(&mut self, dir: CycleDir, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        let Some(id) = self.article.as_ref().map(|a| a.id) else { return };
        if self.nav_blocked(hub, rq, context) {
            return;
        }
        let queue = context.inoink.queue.clone();
        match dir {
            CycleDir::Next => {
                self.article_nav_at = Some(std::time::Instant::now());
                match queue.and_then(|q| q.next_after(id)) {
                    Some(next) => {
                        hub.send(Event::OpenNext(next)).ok();
                    }
                    None => self.close_article(hub, context),
                }
            }
            CycleDir::Previous => match queue.and_then(|q| q.previous_before(id)) {
                Some(prev) => {
                    self.article_nav_at = Some(std::time::Instant::now());
                    hub.send(Event::OpenNext(prev)).ok();
                }
                None => self.notify("No previous article", hub, rq, context),
            },
        }
    }

    /// Input for InoInk articles and linked pages. `Some` when it was handled here.
    fn inoink_input(&mut self, evt: &Event, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> Option<bool> {
        use crate::view::inoink::actions::InoInkEntry;
        let article = self.article.is_some();
        let content = self.interaction_content_rect();
        match *evt {
            Event::Gesture(GestureEvent::Tap(c)) if content.includes(c) => {
                if self.focus.is_some() {
                    return Some(true);
                }
                if self.state == State::AdjustSelection {
                    return None;
                }
                if self.return_rect().is_some_and(|r| r.includes(c)) {
                    self.take_return(hub, rq, context);
                    return Some(true);
                }
                if let Some(link) = self.link_at(c) {
                    self.follow_link(&link, hub, rq, context);
                    return Some(true);
                }
                if article {
                    if let Some(path) = self.image_at(c) {
                        hub.send(Event::OpenImage(path)).ok();
                        return Some(true);
                    }
                }
                let x = c.x - content.min.x;
                let w = content.width() as i32;
                if x < w / 3 {
                    self.go_to_neighbor(CycleDir::Previous, hub, rq, context);
                } else if x >= 2 * w / 3 {
                    self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                } else {
                    self.toggle_bars(None, hub, rq, context);
                }
                Some(true)
            }
            Event::Gesture(GestureEvent::HoldFingerShort(c, _)) if content.includes(c) => {
                if let Some(r) = self.return_rect().filter(|r| r.includes(c)) {
                    // Hold: stay here and forget the way back.
                    self.history.clear();
                    self.doc_return = None;
                    self.return_label = None;
                    rq.add(RenderData::new(self.id, r, UpdateMode::Gui));
                    return Some(true);
                }
                if let Some(link) = self.link_at(c).filter(|l| l.text.starts_with("http:") || l.text.starts_with("https:")) {
                    let radius = scale_by_dpi(24.0, CURRENT_DEVICE.dpi) as i32;
                    self.toggle_link_menu(link.text, true, Rectangle::from_disk(c, radius), rq, context);
                    return Some(true);
                }
                if article {
                    if let Some(path) = self.image_at(c) {
                        hub.send(Event::OpenImage(path)).ok();
                        return Some(true);
                    }
                }
                // In an article a hold on text selects it (Plato's handler) or opens an annotation.
                if self.article.as_ref().map(|a| a.kind) == Some(crate::view::inoink::actions::DocKind::Article) {
                    return None;
                }
                Some(true)
            }
            Event::Gesture(GestureEvent::Swipe { dir: Dir::North | Dir::South, start, end })
            | Event::Gesture(GestureEvent::SlantedSwipe { start, end, .. })
            | Event::Gesture(GestureEvent::Arrow { start, end, .. })
                if content.includes(start) && self.is_article() && self.view_port.zoom_mode == ZoomMode::FitToPage => {
                let (dx, dy) = (end.x - start.x, end.y - start.y);
                if self.focus.is_none() && dy.abs() > dx.abs() && dy.abs() >= self.content_rect().height() as i32 / 5 {
                    // Natural buttons: swiping up is "next"; Inverted swaps it.
                    let next_is_up = context.settings.button_scheme != ButtonScheme::Inverted;
                    self.go_to_article(if (dy < 0) == next_is_up { CycleDir::Next } else { CycleDir::Previous }, hub, rq, context);
                }
                Some(true)
            }
            Event::Gesture(GestureEvent::HoldFingerLong(..))
            | Event::Gesture(GestureEvent::Arrow { .. })
            | Event::Gesture(GestureEvent::MultiArrow { .. })
            | Event::Gesture(GestureEvent::Corner { .. })
            | Event::Gesture(GestureEvent::MultiCorner { .. })
            | Event::Gesture(GestureEvent::Cross(_))
            | Event::Gesture(GestureEvent::Diamond(_))
            | Event::Gesture(GestureEvent::Pinch { .. })
            | Event::Gesture(GestureEvent::Spread { .. })
            | Event::Gesture(GestureEvent::SlantedSwipe { .. })
            | Event::Gesture(GestureEvent::MultiTap(_)) => Some(true),
            Event::Gesture(GestureEvent::HoldButtonShort(code, ..)) => {
                self.held_buttons.insert(code);
                Some(true)
            }
            Event::Device(DeviceEvent::Button { code: code @ (ButtonCode::Forward | ButtonCode::Backward), status: ButtonStatus::Released, .. })
                if self.is_article() && self.held_buttons.contains(&code) => {
                self.held_buttons.remove(&code);
                self.go_to_article(if code == ButtonCode::Forward { CycleDir::Next } else { CycleDir::Previous }, hub, rq, context);
                Some(true)
            }
            Event::ToggleNear(ViewId::LinkMenu, rect) => {
                if let Some(url) = self.web.clone() {
                    self.toggle_link_menu(url, false, rect, rq, context);
                }
                Some(true)
            }
            Event::Close(ViewId::LinkMenu) => {
                if let Some(index) = locate_by_id(self, ViewId::LinkMenu) {
                    rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
                    self.children.remove(index);
                }
                Some(true)
            }
            Event::Close(ViewId::ArticleEnd) => {
                self.close_article_end(rq);
                Some(true)
            }
            Event::Close(ViewId::QrView) => {
                if let Some(index) = locate_by_id(self, ViewId::QrView) {
                    self.children.remove(index);
                }
                rq.add(RenderData::new(self.id, self.rect, UpdateMode::Full));
                Some(true)
            }
            Event::Select(EntryId::InoInk(ref e)) => match e {
                InoInkEntry::ArticleEnd(choice) if article => {
                    self.end_choice(*choice, hub, rq, context);
                    Some(true)
                }
                InoInkEntry::QueueArticle(d) if article => {
                    self.go_to_article(*d, hub, rq, context);
                    Some(true)
                }
                InoInkEntry::OpenLink(u) => {
                    hub.send(Event::OpenWebPage(u.clone())).ok();
                    Some(true)
                }
                InoInkEntry::ShowQr(u) => {
                    if crate::view::inoink::actions::handoff_url(u).is_some() {
                        self.show_qr(u, hub, rq, context);
                    }
                    Some(true)
                }
                InoInkEntry::ExportHighlights(format) => {
                    let msg = match crate::view::inoink::actions::export_highlights(context, *format) {
                        Ok(m) | Err(m) => m,
                    };
                    self.notify(&msg, hub, rq, context);
                    Some(true)
                }
                InoInkEntry::Contents if article => {
                    self.show_toc(hub, rq, context);
                    Some(true)
                }
                InoInkEntry::QrArticle => {
                    match self.article_url(context) {
                        Some(u) => self.show_qr(&u, hub, rq, context),
                        None => self.notify("This article has no web address", hub, rq, context),
                    }
                    Some(true)
                }
                InoInkEntry::ShareArticle => {
                    let id = self.article.as_ref().map(|a| a.id);
                    let rec = id.and_then(|id| context.inoink.store().and_then(|s| s.article_record(id).ok().flatten()));
                    let msg = match rec.filter(|r| !r.canonical_url.is_empty()) {
                        Some(r) => match crate::view::inoink::actions::share_url(context, &r.canonical_url, &r.title) {
                            Ok(m) | Err(m) => m,
                        },
                        None => "This article has no web address".to_string(),
                    };
                    self.notify(&msg, hub, rq, context);
                    Some(true)
                }
                _ => crate::view::inoink::actions::apply_link_action(context, e).map(|msg| {
                    self.notify(&msg, hub, rq, context);
                    true
                }),
            },
            _ => None,
        }
    }

    /// The image under `pt`, if any: its path inside the document root.
    fn image_at(&self, pt: Point) -> Option<PathBuf> {
        for chunk in &self.chunks {
            let (images, _) = self.doc.lock().ok().and_then(|mut doc| doc.image_sources(Location::Exact(chunk.location))).unwrap_or((Vec::new(), 0));
            for img in images {
                let Some(rect) = self.visible_bound(chunk, img.rect) else { continue };
                if rect.includes(pt) {
                    return self.info.file.path.parent().map(|root| root.join(&img.text));
                }
            }
        }
        None
    }

    fn selection_point(&self, mut point: Point) -> (Point, bool) {
        let snap = self.footer_options.enabled && self.footer_rect().includes(point);
        if snap {
            point.y = self.interaction_content_rect().max.y - 1;
        }
        (point, snap)
    }

    fn extend_selection(&mut self, position: Point, snap: bool, rq: &mut RenderQueue) {
        let mut nearest_word = None;
        let mut dmin = u32::MAX;
        let dmax = if snap { u32::MAX } else {
            (scale_by_dpi(RECT_DIST_JITTER, CURRENT_DEVICE.dpi) as i32).pow(2) as u32
        };
        let mut rects = Vec::new();

        for chunk in &self.chunks {
            for word in &self.text[&chunk.location] {
                let Some(rect) = self.visible_bound(chunk, word.rect) else { continue };
                rects.push((rect, word.location));
                let d = position.rdist2(&rect);
                if d < dmax && d < dmin {
                    dmin = d;
                    nearest_word = Some(word.clone());
                }
            }
        }

        let selection = self.selection.as_mut().unwrap();

        if let Some(word) = nearest_word {
            let old_start = selection.start;
            let old_end = selection.end;
            let (start, end) = word.location.min_max(selection.anchor);

            if start == old_start && end == old_end {
                return;
            }

            let (start_low, start_high) = old_start.min_max(start);
            let (end_low, end_high) = old_end.min_max(end);

            if start_low != start_high {
                if let Some(mut i) = rects.iter().position(|(_, loc)| *loc == start_low) {
                    let mut rect = rects[i].0;
                    while i + 1 < rects.len() && rects[i].1 < start_high {
                        let next_rect = rects[i+1].0;
                        if rect.max.y.min(next_rect.max.y) - rect.min.y.max(next_rect.min.y) >
                           rect.height().min(next_rect.height()) as i32 / 2 {
                            if rects[i+1].1 == start_high {
                                if rect.min.x < next_rect.min.x {
                                    rect.max.x = next_rect.min.x;
                                } else {
                                    rect.min.x = next_rect.max.x;
                                }
                                rect.min.y = rect.min.y.min(next_rect.min.y);
                                rect.max.y = rect.max.y.max(next_rect.max.y);
                            } else {
                                rect.absorb(&next_rect);
                            }
                        } else {
                            rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                            rect = next_rect;
                        }
                        i += 1;
                    }
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                }
            }

            if end_low != end_high {
                if let Some(mut i) = rects.iter().rposition(|(_, loc)| *loc == end_high) {
                    let mut rect = rects[i].0;
                    while i > 0 && rects[i].1 > end_low {
                        let prev_rect = rects[i-1].0;
                        if rect.max.y.min(prev_rect.max.y) - rect.min.y.max(prev_rect.min.y) >
                           rect.height().min(prev_rect.height()) as i32 / 2 {
                            if rects[i-1].1 == end_low {
                                if rect.min.x > prev_rect.min.x {
                                    rect.min.x = prev_rect.max.x;
                                } else {
                                    rect.max.x = prev_rect.min.x;
                                }
                                rect.min.y = rect.min.y.min(prev_rect.min.y);
                                rect.max.y = rect.max.y.max(prev_rect.max.y);
                            } else {
                                rect.absorb(&prev_rect);
                            }
                        } else {
                            rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                            rect = prev_rect;
                        }
                        i -= 1;
                    }
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                }
            }

            selection.start = start;
            selection.end = end;
        }
    }

    fn scale_page(&mut self, center: Point, factor: f32, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if self.cache.is_empty() {
            return;
        }

        let current_factor = if let ZoomMode::Custom(sf) = self.view_port.zoom_mode {
            sf
        } else {
            self.cache[&self.current_page].scale
        };

        if let Some(chunk) = self.chunks.iter().find(|chunk| {
            let chunk_rect = chunk.frame - chunk.frame.min + chunk.position;
            chunk_rect.includes(center)
        }) {
            let smw = self.view_port.margin_width;
            let frame = self.cache[&chunk.location].frame;
            self.current_page = chunk.location;
            self.view_port.page_offset = Point::from(factor * Vec2::from(center - chunk.position + chunk.frame.min - frame.min)) -
                                         pt!(self.content_rect().width() as i32 / 2 - smw,
                                             self.content_rect().height() as i32 / 2 - smw);

            self.set_zoom_mode(ZoomMode::Custom(current_factor * factor), false, hub, rq, context);
        }
    }
}

impl View for Reader {
    fn handle_event(&mut self, evt: &Event, hub: &Hub, _bus: &mut Bus, rq: &mut RenderQueue, context: &mut Context) -> bool {
        self.checkpoint_position(context);
        let content = self.interaction_content_rect();
        // The midpoint can be in the document even when one contact began in the footer.
        if self.footer_options.enabled && matches!(*evt,
            Event::Gesture(GestureEvent::Pinch { starts: Some(starts), .. } | GestureEvent::Spread { starts: Some(starts), .. }
                | GestureEvent::Rotate { starts: Some(starts), .. })
                if starts.into_iter().any(|p| !content.includes(p))) {
            return true;
        }
        if self.article.is_some() || self.web.is_some() {
            if let Some(handled) = self.inoink_input(evt, hub, rq, context) {
                return handled;
            }
        }
        match *evt {
            Event::ShowDocument(id, kind) if self.article.as_ref().is_some_and(|a| a.id == id && a.kind != kind) => {
                // The article bar's switch: the next document can return here. The app opens it.
                context.inoink.doc_return = self.article.as_ref().map(|a| (a.id, a.kind));
                false
            },
            Event::ArticleAction(id, ref action) if self.article.as_ref().map(|a| a.id) == Some(id) => {
                self.run_article_action(action, hub, rq, context);
                true
            },
            Event::Select(EntryId::InoInk(crate::view::inoink::actions::InoInkEntry::Article(ref action))) if self.article.is_some() => {
                self.run_article_action(action, hub, rq, context);
                true
            },
            Event::Select(EntryId::InoInk(crate::view::inoink::actions::InoInkEntry::PromptNewTag)) if self.article.is_some() => {
                self.toggle_tag_prompt(Some(true), hub, rq, context);
                true
            },
            Event::Select(EntryId::InoInk(crate::view::inoink::actions::InoInkEntry::OpenDetails(id))) if self.article.is_some() => {
                hub.send(Event::OpenDetails(id)).ok();
                true
            },
            Event::ToggleNear(ViewId::ArticleMenu, rect) => {
                self.toggle_article_menu(rect, rq, context);
                true
            },
            Event::Close(ViewId::ArticleMenu) => {
                if let Some(index) = locate_by_id(self, ViewId::ArticleMenu) {
                    rq.add(RenderData::expose(*self.child(index).rect(), UpdateMode::Gui));
                    self.children.remove(index);
                }
                true
            },
            Event::Close(ViewId::PromptDialog) => {
                self.toggle_tag_prompt(Some(false), hub, rq, context);
                true
            },
            Event::Submit(ViewId::PromptInput, ref text) if self.article.is_some() => {
                self.toggle_tag_prompt(Some(false), hub, rq, context);
                self.run_article_action(&crate::view::inoink::actions::ArticleAction::AddTag(text.clone()), hub, rq, context);
                true
            },
            Event::RetryImage(ref name) if self.article.is_some() => {
                if let Some(id) = self.article.as_ref().map(|a| a.id) {
                    context.inoink.submit(inoink::runtime::Command::RetryImage(id, name.clone()));
                    self.notify("Retrying the image", hub, rq, context);
                }
                true
            },
            Event::Sync(ref u) if self.article.is_some() => {
                context.inoink.apply(u);
                let mine = self.article.as_ref().map(|a| a.id);
                match u {
                    inoink::runtime::Update::Extracted(id, r) if Some(*id) == mine => match r {
                        // Swap in the original page's text, from its start.
                        Ok(_) if self.is_article() => {
                            context.inoink.open_at_start = true;
                            hub.send(Event::ShowDocument(*id, crate::view::inoink::actions::DocKind::Article)).ok();
                        },
                        Ok(_) => (),
                        Err(why) => self.notify(&format!("Could not load the original page: {why}"), hub, rq, context),
                    },
                    inoink::runtime::Update::CommentsRefreshed(id, Err(why)) if Some(*id) == mine => {
                        self.notify(&format!("Could not load the comments: {why}"), hub, rq, context);
                    },
                    inoink::runtime::Update::Cached(id, _) if Some(*id) == mine => {
                        self.notify("Image updated. Reopen the article to see it.", hub, rq, context);
                    },
                    inoink::runtime::Update::CacheFailed(id, _) if Some(*id) == mine => {
                        self.notify("The image could not be downloaded", hub, rq, context);
                    },
                    _ => (),
                }
                true
            },
            Event::Back if self.article.is_some() => {
                self.quit(context);
                if let Some(a) = self.article.clone() {
                    crate::view::inoink::actions::release_article(context, a.id, a.version);
                }
                false
            },
            Event::Gesture(GestureEvent::Rotate { quarter_turns, .. }) if quarter_turns != 0 => {
                let (_, dir) = CURRENT_DEVICE.mirroring_scheme();
                let n = (4 + (context.display.rotation - dir * quarter_turns)) % 4;
                hub.send(Event::Select(EntryId::Rotate(n))).ok();
                true
            },
            Event::Gesture(GestureEvent::Swipe { dir, start, end }) if content.includes(start) => {
                match self.view_port.zoom_mode {
                    ZoomMode::FitToPage | ZoomMode::FitToWidth => {
                        match dir {
                            Dir::West => self.go_to_neighbor(CycleDir::Next, hub, rq, context),
                            Dir::East => self.go_to_neighbor(CycleDir::Previous, hub, rq, context),
                            Dir::South | Dir::North => self.vertical_scroll(start.y - end.y, hub, rq, context),
                        };
                    },
                    ZoomMode::Custom(_) => {
                        match dir {
                            Dir::West | Dir::East => self.directional_scroll(pt!(start.x - end.x, 0), hub, rq, context),
                            Dir::South | Dir::North => self.directional_scroll(pt!(0,start.y - end.y), hub, rq, context),
                        };
                    },
                }
                true
            },
            Event::Gesture(GestureEvent::SlantedSwipe { start, end, .. }) if content.includes(start) => {
                if let ZoomMode::Custom(_) = self.view_port.zoom_mode {
                    self.directional_scroll(start - end, hub, rq, context);
                }
                true
            },
            Event::Gesture(GestureEvent::Spread { axis: Axis::Horizontal, center, .. }) if content.includes(center) => {
                if !self.reflowable {
                    self.set_zoom_mode(ZoomMode::FitToWidth, true, hub, rq, context);
                }
                true

            },
            Event::Gesture(GestureEvent::Pinch { axis: Axis::Horizontal, center, .. }) if content.includes(center) => {
                self.set_zoom_mode(ZoomMode::FitToPage, true, hub, rq, context);
                true
            },
            Event::Gesture(GestureEvent::Spread { axis: Axis::Vertical, center, .. }) if content.includes(center) => {
                if !self.reflowable {
                    self.set_scroll_mode(ScrollMode::Screen, hub, rq, context);
                }
                true

            },
            Event::Gesture(GestureEvent::Pinch { axis: Axis::Vertical, center, .. }) if content.includes(center) => {
                if !self.reflowable {
                    self.set_scroll_mode(ScrollMode::Page, hub, rq, context);
                }
                true
            },
            Event::Gesture(GestureEvent::Spread { axis: Axis::Diagonal, center, factor, .. }) |
            Event::Gesture(GestureEvent::Pinch { axis: Axis::Diagonal, center, factor, .. }) if factor.is_finite() &&
                                                                                            content.includes(center) => {
                self.scale_page(center, factor, hub, rq, context);
                true
            },
            Event::Gesture(GestureEvent::Arrow { dir, .. }) => {
                match dir {
                    Dir::West => {
                        if self.search.is_none() {
                            self.go_to_chapter(CycleDir::Previous, hub, rq, context);
                        } else {
                            self.go_to_results_page(0, hub, rq, context);
                        }
                    },
                    Dir::East => {
                        if self.search.is_none() {
                            self.go_to_chapter(CycleDir::Next, hub, rq, context);
                        } else {
                            let last_page = self.search.as_ref().unwrap().highlights.len() - 1;
                            self.go_to_results_page(last_page, hub, rq, context);
                        }
                    },
                    Dir::North => {
                        self.search_direction = LinearDir::Backward;
                        self.toggle_search_bar(true, hub, rq, context);
                    },
                    Dir::South => {
                        self.search_direction = LinearDir::Forward;
                        self.toggle_search_bar(true, hub, rq, context);
                    },
                }
                true
            },
            Event::Gesture(GestureEvent::Corner { dir, .. }) => {
                match dir {
                    DiagDir::NorthWest => self.go_to_bookmark(CycleDir::Previous, hub, rq, context),
                    DiagDir::NorthEast => self.go_to_bookmark(CycleDir::Next, hub, rq, context),
                    DiagDir::SouthEast => match context.settings.reader.bottom_right_gesture {
                        BottomRightGestureAction::ToggleDithered => {
                            hub.send(Event::Select(EntryId::ToggleDithered)).ok();
                        },
                        BottomRightGestureAction::ToggleInverted => {
                            hub.send(Event::Select(EntryId::ToggleInverted)).ok();
                        },
                    },
                    DiagDir::SouthWest => {
                        if context.settings.frontlight_presets.len() > 1 {
                            if context.settings.frontlight {
                                let lightsensor_level = if CURRENT_DEVICE.has_lightsensor() {
                                    context.lightsensor.level().ok()
                                } else {
                                    None
                                };
                                if let Some(ref frontlight_levels) = guess_frontlight(lightsensor_level, &context.settings.frontlight_presets) {
                                    let LightLevels { intensity, warmth } = *frontlight_levels;
                                    context.frontlight.set_intensity(intensity);
                                    context.frontlight.set_warmth(warmth);
                                }
                            }
                        } else {
                            hub.send(Event::ToggleFrontlight).ok();
                        }
                    },
                };
                true
            },
            Event::Gesture(GestureEvent::MultiCorner { dir, .. }) => {
                match dir {
                    DiagDir::NorthWest => self.go_to_annotation(CycleDir::Previous, hub, rq, context),
                    DiagDir::NorthEast => self.go_to_annotation(CycleDir::Next, hub, rq, context),
                    _ => (),
                }
                true
            },
            Event::Gesture(GestureEvent::Cross(_)) => {
                self.quit(context);
                hub.send(Event::Back).ok();
                true
            },
            Event::Gesture(GestureEvent::Diamond(_)) => {
                self.toggle_bars(None, hub, rq, context);
                true
            },
            Event::Gesture(GestureEvent::HoldButtonShort(code, ..)) => {
                match code {
                    ButtonCode::Backward => self.go_to_chapter(CycleDir::Previous, hub, rq, context),
                    ButtonCode::Forward => self.go_to_chapter(CycleDir::Next, hub, rq, context),
                    _ => (),
                }
                self.held_buttons.insert(code);
                true
            },
            Event::Device(DeviceEvent::Button { code, status: ButtonStatus::Released, .. }) => {
                if !self.held_buttons.remove(&code) {
                    match code {
                        ButtonCode::Backward => {
                            if self.search.is_none() {
                                self.go_to_neighbor(CycleDir::Previous, hub, rq, context);
                            } else {
                                self.go_to_results_neighbor(CycleDir::Previous, hub, rq, context);
                            }
                        },
                        ButtonCode::Forward => {
                            if self.search.is_none() {
                                self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                            } else {
                                self.go_to_results_neighbor(CycleDir::Next, hub, rq, context);
                            }
                        },
                        _ => (),
                    }
                }
                true
            },
            Event::Device(DeviceEvent::Finger { position, status: FingerStatus::Motion, id, .. }) if self.state == State::Selection(id) => {
                let (position, snap) = self.selection_point(position);
                self.extend_selection(position, snap, rq);
                true
            },
            Event::Device(DeviceEvent::Finger { status: FingerStatus::Up, position, id, .. }) if self.state == State::Selection(id) => {
                let (position, snap) = self.selection_point(position);
                if snap {
                    self.extend_selection(position, true, rq);
                }
                self.state = State::Idle;
                let radius = scale_by_dpi(24.0, CURRENT_DEVICE.dpi) as i32;
                self.toggle_selection_menu(Rectangle::from_disk(position, radius), Some(true), rq, context);
                true
            },
            Event::Gesture(GestureEvent::Tap(center)) if self.state == State::AdjustSelection && content.includes(center) => {
                let mut found = None;
                let mut dmin = u32::MAX;
                let dmax = (scale_by_dpi(RECT_DIST_JITTER, CURRENT_DEVICE.dpi) as i32).pow(2) as u32;
                let mut rects = Vec::new();

                for chunk in &self.chunks {
                    for word in &self.text[&chunk.location] {
                        let Some(rect) = self.visible_bound(chunk, word.rect) else { continue };
                        rects.push((rect, word.location));
                        let d = center.rdist2(&rect);
                        if d < dmax && d < dmin {
                            dmin = d;
                            found = Some((word.clone(), rects.len() - 1));
                        }
                    }
                }

                let selection = self.selection.as_mut().unwrap();

                if let Some((word, index)) = found {
                    let old_start = selection.start;
                    let old_end = selection.end;

                    let (start, end) = if word.location <= old_start {
                        (word.location, old_end)
                    } else if word.location >= old_end {
                        (old_start, word.location)
                    } else {
                        let (start_index, end_index) = (rects.iter().position(|(_, loc)| *loc == old_start),
                                                        rects.iter().position(|(_, loc)| *loc == old_end));
                        match (start_index, end_index) {
                            (Some(s), Some(e)) => {
                                if index - s > e - index {
                                    (old_start, word.location)
                                } else {
                                    (word.location, old_end)
                                }
                            },
                            (Some(..), None) => (word.location, old_end),
                            (None, Some(..)) => (old_start, word.location),
                            (None, None) => (old_start, old_end)
                        }
                    };

                    if start == old_start && end == old_end {
                        return true;
                    }

                    let (start_low, start_high) = old_start.min_max(start);
                    let (end_low, end_high) = old_end.min_max(end);

                    if start_low != start_high {
                        if let Some(mut i) = rects.iter().position(|(_, loc)| *loc == start_low) {
                            let mut rect = rects[i].0;
                            while i < rects.len() - 1 && rects[i].1 < start_high {
                                let next_rect = rects[i+1].0;
                                if rect.min.y < next_rect.max.y && next_rect.min.y < rect.max.y {
                                    if rects[i+1].1 == start_high {
                                        if rect.min.x < next_rect.min.x {
                                            rect.max.x = next_rect.min.x;
                                        } else {
                                            rect.min.x = next_rect.max.x;
                                        }
                                        rect.min.y = rect.min.y.min(next_rect.min.y);
                                        rect.max.y = rect.max.y.max(next_rect.max.y);
                                    } else {
                                        rect.absorb(&next_rect);
                                    }
                                } else {
                                    rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                                    rect = next_rect;
                                }
                                i += 1;
                            }
                            rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                        }
                    }

                    if end_low != end_high {
                        if let Some(mut i) = rects.iter().rposition(|(_, loc)| *loc == end_high) {
                            let mut rect = rects[i].0;
                            while i > 0 && rects[i].1 > end_low {
                                let prev_rect = rects[i-1].0;
                                if rect.min.y < prev_rect.max.y && prev_rect.min.y < rect.max.y {
                                    if rects[i-1].1 == end_low {
                                        if rect.min.x > prev_rect.min.x {
                                            rect.min.x = prev_rect.max.x;
                                        } else {
                                            rect.max.x = prev_rect.min.x;
                                        }
                                        rect.min.y = rect.min.y.min(prev_rect.min.y);
                                        rect.max.y = rect.max.y.max(prev_rect.max.y);
                                    } else {
                                        rect.absorb(&prev_rect);
                                    }
                                } else {
                                    rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                                    rect = prev_rect;
                                }
                                i -= 1;
                            }
                            rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                        }
                    }

                    selection.start = start;
                    selection.end = end;
                }
                true
            },
            Event::Gesture(GestureEvent::Tap(center)) if content.includes(center) => {
                if self.focus.is_some() {
                    return true;
                }

                let mut nearest_link = None;
                let mut dmin = u32::MAX;
                let dmax = (scale_by_dpi(RECT_DIST_JITTER, CURRENT_DEVICE.dpi) as i32).pow(2) as u32;

                for chunk in &self.chunks {
                    let (links, _) = self.doc.lock().ok()
                                         .and_then(|mut doc| doc.links(Location::Exact(chunk.location)))
                                         .unwrap_or((Vec::new(), 0));
                    for link in links {
                        let Some(rect) = self.visible_bound(chunk, link.rect) else { continue };
                        let d = center.rdist2(&rect);
                        if d < dmax && d < dmin {
                            dmin = d;
                            nearest_link = Some(link.clone());
                        }
                    }
                }

                if let Some(link) = nearest_link.take() {
                    let pdf_page = Regex::new(r"^#page=(\d+).*$").unwrap();
                    let djvu_page = Regex::new(r"^#([+-])?(\d+)$").unwrap();
                    let toc_page = Regex::new(r"^@(.+)$").unwrap();
                    if let Some(caps) = toc_page.captures(&link.text) {
                        let loc_opt = if caps[1].chars().all(|c| c.is_digit(10)) {
                            caps[1].parse::<usize>()
                                   .map(Location::Exact)
                                   .ok()
                        } else {
                            Some(Location::Uri(caps[1].to_string()))
                        };
                        if let Some(location) = loc_opt {
                            self.quit(context);
                            hub.send(Event::Back).ok();
                            hub.send(Event::GoToLocation(location)).ok();
                        }
                    } else if let Some(caps) = pdf_page.captures(&link.text) {
                        if let Ok(index) = caps[1].parse::<usize>() {
                            self.go_to_page(index.saturating_sub(1), true, hub, rq, context);
                        }
                    } else if let Some(caps) = djvu_page.captures(&link.text) {
                        if let Ok(mut index) = caps[2].parse::<usize>() {
                            let prefix = caps.get(1).map(|m| m.as_str());
                            match prefix {
                                Some("-") => index = self.current_page.saturating_sub(index),
                                Some("+") => index += self.current_page,
                                _ => index = index.saturating_sub(1),
                            }
                            self.go_to_page(index, true, hub, rq, context);
                        }
                    } else if link.text == crate::view::inoink::details::FEED_LINK && self.details_feed.is_some() {
                        if let Some(feed) = self.details_feed.clone() {
                            hub.send(Event::OpenFeed(feed)).ok();
                        }
                    } else {
                        let mut doc = self.doc.lock().unwrap();
                        let loc = Location::LocalUri(self.current_page, link.text.clone());
                        if let Some(location) = doc.resolve_location(loc) {
                            hub.send(Event::GoTo(location)).ok();
                        } else {
                            if link.text == inoink::content::discussion::COMMENTS_SCHEME || link.text == inoink::content::discussion::ARTICLE_SCHEME {
                                let kind = if link.text == inoink::content::discussion::COMMENTS_SCHEME { crate::view::inoink::actions::DocKind::Comments } else { crate::view::inoink::actions::DocKind::Article };
                                drop(doc);
                                self.switch_document(kind, hub, context);
                            } else if let Some(name) = link.text.strip_prefix(inoink::content::RETRY_SCHEME) {
                                hub.send(Event::RetryImage(name.to_string())).ok();
                            } else if link.text.starts_with("https:") || link.text.starts_with("http:") {
                                drop(doc);
                                show_notification(self, link.text.clone(), hub, rq, context);
                            } else {
                                eprintln!("Can't resolve URI: {}.", link.text);
                            }
                        }
                    }
                    return true;
                }

                if self.article.is_some() {
                    if let Some(path) = self.image_at(center) {
                        hub.send(Event::OpenImage(path)).ok();
                        return true;
                    }
                }

                if let ZoomMode::Custom(_) = self.view_port.zoom_mode {
                    let dx = self.rect.width() as i32 - 2 * self.view_port.margin_width;
                    let dy = content.height() as i32 - 2 * self.view_port.margin_width;
                    match Region::from_point(center, content,
                                             context.settings.reader.strip_width,
                                             context.settings.reader.corner_width) {
                        Region::Corner(diag_dir) => {
                            match diag_dir {
                                DiagDir::NorthEast => self.directional_scroll(pt!(dx, -dy), hub, rq, context),
                                DiagDir::SouthEast => self.directional_scroll(pt!(dx, dy), hub, rq, context),
                                DiagDir::SouthWest => self.directional_scroll(pt!(-dx, dy), hub, rq, context),
                                DiagDir::NorthWest => self.directional_scroll(pt!(-dx, -dy), hub, rq, context),
                            }
                        },
                        Region::Strip(dir) => {
                            match dir {
                                Dir::North => self.directional_scroll(pt!(0, -dy), hub, rq, context),
                                Dir::East => self.directional_scroll(pt!(dx, 0), hub, rq, context),
                                Dir::South => self.directional_scroll(pt!(0, dy), hub, rq, context),
                                Dir::West => self.directional_scroll(pt!(-dx, 0), hub, rq, context),
                            }
                        },
                        Region::Center => self.toggle_bars(None, hub, rq, context),
                    }

                    return true;
                }

                match Region::from_point(center, content,
                                         context.settings.reader.strip_width,
                                         context.settings.reader.corner_width) {
                    Region::Corner(diag_dir) => {
                        match diag_dir {
                            DiagDir::NorthWest => self.go_to_last_page(hub, rq, context),
                            DiagDir::NorthEast => self.toggle_bookmark(rq),
                            DiagDir::SouthEast => {
                                if self.search.is_none() {
                                    match context.settings.reader.south_east_corner {
                                        SouthEastCornerAction::GoToPage => {
                                            hub.send(Event::Toggle(ViewId::GoToPage)).ok();
                                        },
                                        SouthEastCornerAction::NextPage => {
                                            self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                                        },
                                    }
                                } else {
                                    self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                                }
                            },
                            DiagDir::SouthWest => {
                                if self.search.is_none() {
                                    if self.ephemeral && self.info.file.path == PathBuf::from(MEM_SCHEME) {
                                        self.quit(context);
                                        hub.send(Event::Back).ok();
                                    } else {
                                        hub.send(Event::Show(ViewId::TableOfContents)).ok();
                                    }
                                } else {
                                    self.go_to_neighbor(CycleDir::Previous, hub, rq, context);
                                }
                            },
                        }
                    },
                    Region::Strip(dir) => {
                        match dir {
                            Dir::West => {
                                if self.search.is_none() {
                                    match context.settings.reader.west_strip {
                                        WestStripAction::PreviousPage => {
                                            self.go_to_neighbor(CycleDir::Previous, hub, rq, context);
                                        }
                                        WestStripAction::NextPage => {
                                            self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                                        }
                                        WestStripAction::None => (),
                                    }
                                } else {
                                    self.go_to_results_neighbor(CycleDir::Previous, hub, rq, context);
                                }
                            },
                            Dir::East => {
                                if self.search.is_none() {
                                    match context.settings.reader.east_strip {
                                        EastStripAction::PreviousPage => {
                                            self.go_to_neighbor(CycleDir::Previous, hub, rq, context);
                                        }
                                        EastStripAction::NextPage => {
                                            self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                                        }
                                        EastStripAction::None => (),
                                    }
                                } else {
                                    self.go_to_results_neighbor(CycleDir::Next, hub, rq, context);
                                }
                            },
                            Dir::South => match context.settings.reader.south_strip {
                                SouthStripAction::ToggleBars => {
                                    self.toggle_bars(None, hub, rq, context);
                                }
                                SouthStripAction::NextPage => {
                                    self.go_to_neighbor(CycleDir::Next, hub, rq, context);
                                }
                            },
                            Dir::North => self.toggle_bars(None, hub, rq, context),
                        }
                    },
                    Region::Center => self.toggle_bars(None, hub, rq, context),
                }

                true
            },
            Event::Gesture(GestureEvent::HoldFingerShort(center, id)) if content.includes(center) => {
                if self.focus.is_some() {
                    return true;
                }

                let mut found = None;
                let mut dmin = u32::MAX;
                let dmax = (scale_by_dpi(RECT_DIST_JITTER, CURRENT_DEVICE.dpi) as i32).pow(2) as u32;

                if let Some(rect) = self.selection_rect() {
                    let d = center.rdist2(&rect);
                    if d < dmax {
                        self.state = State::Idle;
                        let radius = scale_by_dpi(24.0, CURRENT_DEVICE.dpi) as i32;
                        self.toggle_selection_menu(Rectangle::from_disk(center, radius), Some(true), rq, context);
                    }
                    return true;
                }

                for chunk in &self.chunks {
                    for word in &self.text[&chunk.location] {
                        let Some(rect) = self.visible_bound(chunk, word.rect) else { continue };
                        let d = center.rdist2(&rect);
                        if d < dmax && d < dmin {
                            dmin = d;
                            found = Some((word.clone(), rect));
                        }
                    }
                }

                if let Some((nearest_word, rect)) = found {
                    let anchor = nearest_word.location;
                    if let Some(annot) = self.annotations.values().flatten()
                                             .find(|annot| anchor >= annot.selection[0] && anchor <= annot.selection[1]).cloned() {
                        if matches!(annot.source, AnnotationSource::Inoreader(_)) {
                            let msg = if annot.note.is_empty() {
                                "Highlighted in Inoreader.".to_string()
                            } else {
                                format!("Note from Inoreader: {}", truncate_chars(&annot.note, 200))
                            };
                            show_notification(self, msg, hub, rq, context);
                        } else {
                            let radius = scale_by_dpi(24.0, CURRENT_DEVICE.dpi) as i32;
                            self.toggle_annotation_menu(&annot, Rectangle::from_disk(center, radius), Some(true), rq, context);
                        }
                    } else {
                        self.selection = Some(Selection {
                            start: anchor,
                            end: anchor,
                            anchor,
                        });
                        self.state = State::Selection(id);
                        rq.add(RenderData::new(self.id, rect, UpdateMode::Fast));
                    }
                }

                true
            },
            Event::Gesture(GestureEvent::HoldFingerLong(center, _)) if content.includes(center) => {
                if let Some(text) = self.selected_text() {
                    let query = text.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
                    let language = self.info.language.clone();
                    hub.send(Event::Select(EntryId::Launch(AppCmd::Dictionary { query, language }))).ok();
                }
                self.selection = None;
                self.state = State::Idle;
                true
            },
            Event::Update(mode) => {
                self.update(Some(mode), hub, rq, context);
                true
            },
            Event::LoadPixmap(location) => {
                self.load_pixmap(location);
                true
            },
            Event::Submit(ViewId::GoToPageInput, ref text) => {
                let re = Regex::new(r#"^([-+'])?(.+)$"#).unwrap();
                if let Some(caps) = re.captures(text) {
                    let prefix = caps.get(1).map(|m| m.as_str());
                    if prefix == Some("'") {
                        if let Some(location) = self.find_page_by_name(&caps[2]) {
                            self.go_to_page(location, true, hub, rq, context);
                        }
                    } else {
                        if text == "_" {
                            let location = (context.rng.next_u64() % self.pages_count as u64) as usize;
                            self.go_to_page(location, true, hub, rq, context);
                        } else if text == "(" {
                            self.go_to_page(0, true, hub, rq, context);
                        } else if text == ")" {
                            self.go_to_page(self.pages_count.saturating_sub(1), true, hub, rq, context);
                        } else if let Some(percent) = text.strip_suffix('%') {
                            if let Ok(number) = percent.parse::<f64>() {
                                let location = (number.max(0.0).min(100.0) / 100.0 * self.pages_count as f64).round() as usize;
                                self.go_to_page(location, true, hub, rq, context);
                            }
                        } else if let Ok(number) = caps[2].parse::<f64>() {
                            let location = {
                                let bpp = if self.synthetic { BYTES_PER_PAGE } else { 1.0 };
                                let mut index = (number * bpp).max(0.0).round() as usize;
                                match prefix {
                                    Some("-") => index = self.current_page.saturating_sub(index),
                                    Some("+") => index += self.current_page,
                                    _ => index = index.saturating_sub(1/(bpp as usize)),
                                }
                                index
                            };
                            self.go_to_page(location, true, hub, rq, context);
                        }
                    }
                }
                true
            },
            Event::Submit(ViewId::GoToResultsPageInput, ref text) => {
                if let Ok(index) = text.parse::<usize>() {
                    self.go_to_results_page(index.saturating_sub(1), hub, rq, context);
                }
                true
            },
            Event::Submit(ViewId::NamePageInput, ref text) => {
                if !text.is_empty() {
                    if let Some(ref mut r) = self.info.reader {
                        r.page_names.insert(self.current_page, text.to_string());
                    }
                }
                self.toggle_keyboard(false, None, hub, rq, context);
                true
            },
            Event::Submit(ViewId::EditNoteInput, ref note) => {
                let selection = self.selection.take().map(|sel| [sel.start, sel.end]);

                if let Some(sel) = selection {
                    let text = self.text_excerpt(sel).unwrap();
                    let source = self.persist_new_highlight(sel, note, hub, rq, context);
                    if let Some(r) = self.info.reader.as_mut() {
                        let (style, color) = highlight_defaults(context);
                        r.annotations.push(Annotation {
                            selection: sel,
                            note: note.to_string(),
                            text,
                            modified: Local::now().naive_local(),
                            source,
                            style,
                            color,
                        });
                    }
                    if let Some(rect) = self.text_rect(sel) {
                        rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                    }
                } else {
                    if let Some(sel) = self.target_annotation.take() {
                        let mut local = None;
                        if let Some(annot) = self.find_annotation_mut(sel) {
                            annot.note = note.to_string();
                            annot.modified = Local::now().naive_local();
                            if let AnnotationSource::Local(uid) = &annot.source {
                                local = Some(uid.clone());
                            }
                        }
                        if let Some(uid) = local {
                            self.save_highlight_note(&uid, note, context);
                        }
                        if let Some(rect) = self.text_rect(sel) {
                            rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                        }
                    }
                }

                self.update_annotations();
                self.toggle_keyboard(false, None, hub, rq, context);
                true
            },
            Event::Submit(ViewId::ReaderSearchInput, ref text) => {
                match make_query(text) {
                    Some(query) => {
                        self.search(text, query, hub, rq);
                        self.toggle_keyboard(false, None, hub, rq, context);
                        self.toggle_results_bar(true, rq, context);
                    },
                    None => {
                        show_notification(self, "Invalid search query.".to_string(),
                                                      hub, rq, context);
                    },
                }
                true
            },
            Event::Page(dir) => {
                self.go_to_neighbor(dir, hub, rq, context);
                true
            },
            Event::GoTo(location) | Event::Select(EntryId::GoTo(location)) => {
                self.go_to_page(location, true, hub, rq, context);
                true
            },
            Event::GoToLocation(ref location) => {
                let offset_opt = {
                    let mut doc = self.doc.lock().unwrap();
                    doc.resolve_location(location.clone())
                };
                if let Some(offset) = offset_opt {
                    self.go_to_page(offset, true, hub, rq, context);
                }
                true
            },
            Event::Chapter(dir) => {
                self.go_to_chapter(dir, hub, rq, context);
                true
            },
            Event::ResultsPage(dir) => {
                self.go_to_results_neighbor(dir, hub, rq, context);
                true
            },
            Event::CropMargins(ref margin) => {
                let current_page = self.current_page;
                self.crop_margins(current_page, margin.as_ref(), hub, rq, context);
                true
            },
            Event::Toggle(ViewId::TopBottomBars) => {
                self.toggle_bars(None, hub, rq, context);
                true
            },
            Event::Toggle(ViewId::GoToPage) => {
                self.toggle_go_to_page(None, ViewId::GoToPage, hub, rq, context);
                true
            },
            Event::Toggle(ViewId::GoToResultsPage) => {
                self.toggle_go_to_page(None, ViewId::GoToResultsPage, hub, rq, context);
                true
            },
            // Dragging an Aa panel slider reflows the page as it goes.
            Event::Slider(id @ (SliderId::FontSize | SliderId::LineHeight | SliderId::MarginWidth), v, FingerStatus::Down)
                if self.article.is_some() && locate_by_id(self, ViewId::TextPanel).is_some() => {
                self.live_text = Some(LiveText { pending: None, tick_due: false, last_reflow: None });
                self.queue_live_text(id, v, hub);
                true
            },
            Event::Slider(id @ (SliderId::FontSize | SliderId::LineHeight | SliderId::MarginWidth), v, FingerStatus::Motion)
                if self.live_text.is_some() => {
                self.queue_live_text(id, v, hub);
                true
            },
            Event::LiveTextTick => {
                self.live_text_tick(hub, rq, context);
                true
            },
            Event::Slider(id @ (SliderId::FontSize | SliderId::LineHeight | SliderId::MarginWidth), v, FingerStatus::Up) => {
                let change = if id == SliderId::FontSize && self.article.is_none() {
                    TextChange { font_size: Some(v), ..Default::default() }
                } else {
                    TextChange::from_slider(id, v)
                };
                let live = self.live_text.take();
                let reflowed = live.as_ref().is_some_and(|l| l.last_reflow.is_some());
                if self.article.is_some() && self.text_unchanged(&change, context) {
                    if reflowed {
                        // The page already shows the final value: just clean it up.
                        self.show_restyled(Restyle::Release, hub, rq, context);
                    } else {
                        self.update_tool_bar(rq, context);
                    }
                } else {
                    let mode = if live.is_some() { Restyle::Release } else { Restyle::Normal };
                    self.restyle(change, mode, hub, rq, context);
                }
                true
            },
            Event::TextPreset(action) if self.article.is_some() => {
                self.text_preset_action(action, hub, rq, context);
                true
            },
            Event::Select(EntryId::DeleteTextPreset(index)) => {
                let presets = &mut context.settings.reader.text_presets;
                if index < presets.len() {
                    let removed = presets.remove(index);
                    let chosen = &mut context.settings.reader.text_preset;
                    if chosen.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&removed.name)) {
                        *chosen = None;
                    }
                    save_reader_settings(context);
                    self.update_tool_bar(rq, context);
                }
                true
            },
            Event::Close(ViewId::TextPresetName) => {
                self.toggle_preset_name_prompt(Some(false), hub, rq, context);
                true
            },
            Event::Submit(ViewId::TextPresetNameInput, ref text) => {
                self.toggle_preset_name_prompt(Some(false), hub, rq, context);
                self.save_new_preset(text, hub, rq, context);
                true
            },
            Event::Toggle(ViewId::TextPanel) if self.article.is_some() => {
                self.toggle_text_panel(None, hub, rq, context);
                true
            },
            Event::Close(ViewId::TextPanel) => {
                self.toggle_text_panel(Some(false), hub, rq, context);
                true
            },
            Event::Slider(SliderId::ContrastExponent, exponent, FingerStatus::Up) => {
                self.set_contrast_exponent(exponent, hub, rq, context);
                true
            },
            Event::Slider(SliderId::ContrastGray, gray, FingerStatus::Up) => {
                self.set_contrast_gray(gray, hub, rq, context);
                true
            },
            Event::ToggleNear(ViewId::TitleMenu, rect) => {
                self.toggle_title_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::MainMenu, rect) => {
                toggle_main_menu(self, rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::BatteryMenu, rect) => {
                toggle_battery_menu(self, rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::ClockMenu, rect) => {
                toggle_clock_menu(self, rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::MarginCropperMenu, rect) => {
                self.toggle_margin_cropper_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::SearchMenu, rect) => {
                self.toggle_search_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::FontFamilyMenu, rect) => {
                self.toggle_font_family_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::FontSizeMenu, rect) => {
                self.toggle_font_size_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::TextAlignMenu, rect) => {
                self.toggle_text_align_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::MarginWidthMenu, rect) => {
                self.toggle_margin_width_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::LineHeightMenu, rect) => {
                self.toggle_line_height_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::ContrastExponentMenu, rect) => {
                self.toggle_contrast_exponent_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::ContrastGrayMenu, rect) => {
                self.toggle_contrast_gray_menu(rect, None, rq, context);
                true
            },
            Event::ToggleNear(ViewId::PageMenu, rect) => {
                self.toggle_page_menu(rect, None, rq, context);
                true
            },
            Event::Close(ViewId::MainMenu) => {
                toggle_main_menu(self, Rectangle::default(), Some(false), rq, context);
                true
            },
            Event::Close(ViewId::SearchBar) => {
                self.toggle_results_bar(false, rq, context);
                self.toggle_search_bar(false, hub, rq, context);
                if let Some(ref mut s) = self.search {
                    s.running.store(false, AtomicOrdering::Relaxed);
                    self.render_results(rq);
                    self.search = None;
                }
                true
            },
            Event::Close(ViewId::GoToPage) => {
                self.toggle_go_to_page(Some(false), ViewId::GoToPage, hub, rq, context);
                true
            },
            Event::Close(ViewId::GoToResultsPage) => {
                self.toggle_go_to_page(Some(false), ViewId::GoToResultsPage, hub, rq, context);
                true
            },
            Event::Close(ViewId::SelectionMenu) => {
                if self.state == State::Idle && self.target_annotation.is_none() {
                    if let Some(rect) = self.selection_rect() {
                        self.selection = None;
                        rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                    }
                }
                false
            },
            Event::Close(ViewId::EditNote) => {
                self.toggle_edit_note(None, Some(false), hub, rq, context);
                if let Some(rect) = self.selection_rect() {
                    self.selection = None;
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                }
                self.target_annotation = None;
                false
            },
            Event::Close(ViewId::NamePage) => {
                self.toggle_keyboard(false, None, hub, rq, context);
                false
            },
            Event::Show(ViewId::TableOfContents) => {
                self.show_toc(hub, rq, context);
                true
            },
            Event::Select(EntryId::Annotations) => {
                self.toggle_bars(Some(false), hub, rq, context);
                let mut starts = self.annotations.values().flatten()
                                     .map(|annot| annot.selection[0]).collect::<Vec<TextLocation>>();
                starts.sort();
                let active_range = starts.first().cloned().zip(starts.last().cloned());
                if let Some(mut annotations) = self.info.reader.as_ref().map(|r| &r.annotations).cloned() {
                    annotations.sort_by(|a, b| a.selection[0].cmp(&b.selection[0]));
                    let html = annotations_as_html(&annotations, active_range);
                    let link_uri = annotations.iter()
                                              .filter(|annot| annot.selection[0].location() <= self.current_page)
                                              .max_by_key(|annot| annot.selection[0])
                                              .map(|annot| format!("@{}", annot.selection[0].location()));
                    hub.send(Event::OpenHtml(html, link_uri)).ok();
                }
                true
            },
            Event::Select(EntryId::Bookmarks) => {
                self.toggle_bars(Some(false), hub, rq, context);
                if let Some(bookmarks) = self.info.reader.as_ref().map(|r| &r.bookmarks) {
                    let html = bookmarks_as_html(bookmarks, self.current_page, self.synthetic);
                    let link_uri = bookmarks.range(..= self.current_page).next_back()
                                            .map(|index| format!("@{}", index));
                    hub.send(Event::OpenHtml(html, link_uri)).ok();
                }
                true
            },
            Event::Show(ViewId::SearchBar) => {
                self.toggle_search_bar(true, hub, rq, context);
                true
            },
            Event::Show(ViewId::MarginCropper) => {
                self.toggle_margin_cropper(true, hub, rq, context);
                true
            },
            Event::Close(ViewId::MarginCropper) => {
                self.toggle_margin_cropper(false, hub, rq, context);
                true
            },
            Event::SearchResult(location, ref rects) => {
                if self.search.is_none() {
                    return true;
                }

                let mut results_count = 0;

                if let Some(ref mut s) = self.search {
                    let pages_count = s.highlights.len();
                    s.highlights.entry(location).or_insert_with(Vec::new).push(rects.clone());
                    s.results_count += 1;
                    results_count = s.results_count;
                    if results_count > 1 && location <= self.current_page && s.highlights.len() > pages_count {
                        s.current_page += 1;
                    }
                }

                self.update_results_bar(rq);

                if results_count == 1 {
                    self.toggle_results_bar(false, rq, context);
                    self.toggle_search_bar(false, hub, rq, context);
                    self.go_to_page(location, true, hub, rq, context);
                } else if location == self.current_page {
                    self.update(None, hub, rq, context);
                }

                true
            },
            Event::EndOfSearch => {
                let results_count = self.search.as_ref().map(|s| s.results_count)
                                        .unwrap_or(usize::MAX);
                if results_count == 0 {
                    show_notification(self, "No search results.".to_string(),
                                                  hub, rq, context);
                    self.toggle_search_bar(true, hub, rq, context);
                    hub.send(Event::Focus(Some(ViewId::ReaderSearchInput))).ok();
                }
                true
            },
            Event::Select(EntryId::AnnotateSelection) => {
                self.toggle_edit_note(None, Some(true), hub, rq, context);
                true
            },
            Event::Select(EntryId::HighlightSelection) => {
                if let Some(sel) = self.selection.take() {
                    let text = self.text_excerpt([sel.start, sel.end]).unwrap();
                    let source = self.persist_new_highlight([sel.start, sel.end], "", hub, rq, context);
                    if let Some(r) = self.info.reader.as_mut() {
                        let (style, color) = highlight_defaults(context);
                        r.annotations.push(Annotation {
                            selection: [sel.start, sel.end],
                            note: String::new(),
                            text,
                            modified: Local::now().naive_local(),
                            source,
                            style,
                            color,
                        });
                    }
                    if let Some(rect) = self.text_rect([sel.start, sel.end]) {
                        rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                    }
                    self.update_annotations();
                }

                true
            },
            Event::Select(EntryId::DefineSelection) => {
                if let Some(text) = self.selected_text() {
                    let query = text.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
                    let language = self.info.language.clone();
                    hub.send(Event::Select(EntryId::Launch(AppCmd::Dictionary { query, language }))).ok();
                }
                self.selection = None;
                true
            },
            Event::Select(EntryId::SearchForSelection) => {
                if let Some(text) = self.selected_text() {
                    let text = text.trim_matches(|c: char| !c.is_alphanumeric());
                    match make_query(text) {
                        Some(query) => {
                            self.search(text, query, hub, rq);
                        },
                        None => {
                            show_notification(self, "Invalid search query.".to_string(),
                                                          hub, rq, context);
                        },
                    }
                }
                if let Some(rect) = self.selection_rect() {
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                }
                self.selection = None;
                true
            },
            Event::Select(EntryId::GoToSelectedPageName) => {
                if let Some(loc) = self.selected_text().and_then(|text| {
                    let end = text.find(|c: char| !c.is_ascii_digit() &&
                                                  Digit::from_char(c).is_err() &&
                                                  !c.is_ascii_uppercase())
                                  .unwrap_or_else(|| text.len());
                    self.find_page_by_name(&text[..end])
                }) {
                    self.go_to_page(loc, true, hub, rq, context);
                }
                if let Some(rect) = self.selection_rect() {
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                }
                self.selection = None;
                true
            },
            Event::Select(EntryId::AdjustSelection) => {
                self.state = State::AdjustSelection;
                true
            },
            Event::Select(EntryId::EditAnnotationNote(sel)) => {
                let text = self.find_annotation_ref(sel).map(|annot| annot.note.clone());
                self.toggle_edit_note(text, Some(true), hub, rq, context);
                self.target_annotation = Some(sel);
                true
            },
            Event::Select(EntryId::RemoveAnnotationNote(sel)) => {
                let mut local = None;
                if let Some(annot) = self.find_annotation_mut(sel) {
                    annot.note.clear();
                    annot.modified = Local::now().naive_local();
                    if let AnnotationSource::Local(uid) = &annot.source {
                        local = Some(uid.clone());
                    }
                    self.update_annotations();
                }
                if let Some(uid) = local {
                    self.save_highlight_note(&uid, "", context);
                }
                if let Some(rect) = self.text_rect(sel) {
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                }
                true
            },
            Event::Select(EntryId::HighlightStyle(sel, style)) => {
                self.restyle_annotation(sel, Some(style), None, rq, context);
                true
            },
            Event::Select(EntryId::HighlightColor(sel, color)) => {
                self.restyle_annotation(sel, None, Some(color), rq, context);
                true
            },
            Event::Select(EntryId::RemoveAnnotation(sel)) => {
                let removed: Vec<String> = self.info.reader.as_ref().map(|r| {
                    r.annotations.iter()
                     .filter(|a| a.selection[0] == sel[0] && a.selection[1] == sel[1])
                     .filter_map(|a| if let AnnotationSource::Local(uid) = &a.source { Some(uid.clone()) } else { None })
                     .collect()
                }).unwrap_or_default();
                if !removed.is_empty() {
                    let now = inoink::util::now_secs();
                    if let Some(store) = context.inoink.store_mut() {
                        for uid in &removed {
                            let _ = store.delete_highlight(uid, now);
                        }
                    }
                }
                if let Some(annotations) = self.info.reader.as_mut().map(|r| &mut r.annotations) {
                    annotations.retain(|annot| matches!(annot.source, AnnotationSource::Inoreader(_)) || annot.selection[0] != sel[0] || annot.selection[1] != sel[1]);
                    self.update_annotations();
                }
                if let Some(rect) = self.text_rect(sel) {
                    rq.add(RenderData::new(self.id, rect, UpdateMode::Gui));
                }
                true
            },
            Event::Select(EntryId::SetZoomMode(zoom_mode)) => {
                self.set_zoom_mode(zoom_mode, true, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetScrollMode(scroll_mode)) => {
                self.set_scroll_mode(scroll_mode, hub, rq, context);
                true
            },
            Event::Select(EntryId::Save) => {
                let name = format!("{}-{}.{}", self.info.title.to_lowercase().replace(' ', "_"),
                                   Local::now().format("%Y%m%d_%H%M%S"),
                                   self.info.file.kind);
                let doc = self.doc.lock().unwrap();
                let msg = match doc.save(&name) {
                    Err(e) => format!("{}", e),
                    Ok(()) => format!("Saved {}.", name),
                };
                drop(doc);
                show_notification(self, msg, hub, rq, context);
                true
            },
            Event::Select(EntryId::ApplyCroppings(index, scheme)) => {
                self.info.reader.as_mut().map(|r| {
                    if r.cropping_margins.is_none() {
                        r.cropping_margins = Some(CroppingMargins::Any(Margin::default()));
                    }
                    r.cropping_margins.as_mut().map(|c| c.apply(index, scheme))
                });
                true
            },
            Event::Select(EntryId::RemoveCroppings) => {
                if let Some(r) = self.info.reader.as_mut() {
                    r.cropping_margins = None;
                }
                self.cache.clear();
                self.update(None, hub, rq, context);
                true
            },
            Event::Select(EntryId::SearchDirection(dir)) => {
                self.search_direction = dir;
                true
            },
            Event::Select(EntryId::SetFontFamily(ref font_family)) => {
                self.set_font_family(font_family, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetTextAlign(text_align)) => {
                self.set_text_align(text_align, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetFontSize(v)) => {
                let font_size = self.info.reader.as_ref()
                                    .and_then(|r| r.font_size)
                                    .unwrap_or(context.settings.reader.font_size);
                let font_size = font_size - 1.0 + v as f32 / 10.0;
                self.set_font_size(font_size, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetMarginWidth(width)) => {
                self.set_margin_width(width, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetLineHeight(v)) => {
                let line_height = 1.0 + v as f32 / 10.0;
                self.set_line_height(line_height, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetContrastExponent(v)) => {
                let exponent = 1.0 + v as f32 / 2.0;
                self.set_contrast_exponent(exponent, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetContrastGray(v)) => {
                let gray = ((1 << 8) - (1 << (8 - v))) as f32;
                self.set_contrast_gray(gray, hub, rq, context);
                true
            },
            Event::Select(EntryId::SetPageName) => {
                self.toggle_name_page(None, hub, rq, context);
                true
            },
            Event::Select(EntryId::RemovePageName) => {
                if let Some(ref mut r) = self.info.reader {
                    r.page_names.remove(&self.current_page);
                }
                true
            },
            Event::Select(EntryId::ToggleInverted) => {
                self.update_noninverted_regions(!context.fb.inverted());
                false
            },
            Event::Reseed => {
                self.reseed(rq, context);
                true
            },
            Event::ToggleFrontlight => {
                if let Some(index) = locate::<TopBar>(self) {
                    self.child_mut(index).downcast_mut::<TopBar>().unwrap()
                        .update_frontlight_icon(rq, context);
                }
                true
            },
            Event::Device(DeviceEvent::Button { code: ButtonCode::Home, status: ButtonStatus::Pressed, .. }) => {
                self.quit(context);
                hub.send(Event::Back).ok();
                true
            },
            Event::Select(EntryId::Quit) |
            Event::Select(EntryId::Reboot) |
            Event::Back |
            Event::Suspend => {
                self.quit(context);
                false
            },
            Event::Focus(v) => {
                if self.focus != v {
                    if let Some(ViewId::ReaderSearchInput) = v {
                        self.toggle_results_bar(false, rq, context);
                        if let Some(ref mut s) = self.search {
                            s.running.store(false, AtomicOrdering::Relaxed);
                        }
                        self.render_results(rq);
                        self.search = None;
                    }
                    self.focus = v;
                    if v.is_some() {
                        self.toggle_keyboard(true, v, hub, rq, context);
                    }
                }
                true
            },
            _ => false,
        }
    }

    fn render(&self, fb: &mut dyn Framebuffer, rect: Rectangle, fonts: &mut Fonts) {
        fb.draw_rectangle(&rect, WHITE);
        let Some(rect) = rect.intersection(&self.content_rect()) else { return };

        for chunk in &self.chunks {
            let Resource { ref pixmap, scale, .. } = self.cache[&chunk.location];
            let chunk_rect = chunk.frame - chunk.frame.min + chunk.position;

            if let Some(region_rect) = rect.intersection(&chunk_rect) {
                let chunk_frame = region_rect - chunk.position + chunk.frame.min;
                let chunk_position = region_rect.min;
                fb.draw_framed_pixmap_contrast(pixmap, &chunk_frame, chunk_position, self.contrast.exponent, self.contrast.gray);

                if let Some(rects) = self.noninverted_regions.get(&chunk.location) {
                    for r in rects {
                        let rect = (*r * scale).to_rect() - chunk.frame.min + chunk.position;
                        if let Some(ref image_rect) = rect.intersection(&region_rect) {
                            fb.invert_region(image_rect);
                        }
                    }
                }

                if let Some(groups) = self.search.as_ref().and_then(|s| s.highlights.get(&chunk.location)) {
                    for rects in groups {
                        let mut last_rect: Option<Rectangle> = None;
                        for r in rects {
                            let rect = (*r * scale).to_rect() - chunk.frame.min + chunk.position;
                            if let Some(ref search_rect) = rect.intersection(&region_rect) {
                                fb.invert_region(search_rect);
                            }
                            if let Some(last) = last_rect {
                                if rect.max.y.min(last.max.y) - rect.min.y.max(last.min.y) > rect.height().min(last.height()) as i32 / 2 &&
                                   (last.max.x < rect.min.x || rect.max.x < last.min.x) {
                                    let space = if last.max.x < rect.min.x {
                                        rect![last.max.x, (last.min.y + rect.min.y) / 2,
                                              rect.min.x, (last.max.y + rect.max.y) / 2]
                                    } else {
                                        rect![rect.max.x, (last.min.y + rect.min.y) / 2,
                                              last.min.x, (last.max.y + rect.max.y) / 2]
                                    };
                                    if let Some(ref res_rect) = space.intersection(&region_rect) {
                                        fb.invert_region(res_rect);
                                    }
                                }
                            }
                            last_rect = Some(rect);
                        }
                    }
                }

                if let Some(annotations) = self.annotations.get(&chunk.location) {
                    let colour = CURRENT_DEVICE.color_samples() > 1;
                    for annot in annotations {
                        let [start, end] = annot.selection;
                        let Some(text) = self.text.get(&chunk.location) else { continue };
                        // The words and the spaces between those on the same line.
                        let mut rects: Vec<Rectangle> = Vec::new();
                        let mut last_rect: Option<Rectangle> = None;
                        for word in text.iter().filter(|w| w.location >= start && w.location <= end) {
                            let rect = (word.rect * scale).to_rect() - chunk.frame.min + chunk.position;
                            if let Some(last) = last_rect {
                                // Are `rect` and `last` on the same line?
                                if rect.max.y.min(last.max.y) - rect.min.y.max(last.min.y) > rect.height().min(last.height()) as i32 / 2 &&
                                   (last.max.x < rect.min.x || rect.max.x < last.min.x) {
                                    let space = if last.max.x < rect.min.x {
                                        rect![last.max.x, (last.min.y + rect.min.y) / 2,
                                              rect.min.x, (last.max.y + rect.max.y) / 2]
                                    } else {
                                        rect![rect.max.x, (last.min.y + rect.min.y) / 2,
                                              last.min.x, (last.max.y + rect.max.y) / 2]
                                    };
                                    rects.push(space);
                                }
                            }
                            rects.push(rect);
                            last_rect = Some(rect);
                        }
                        let mark = crate::view::inoink::highlight_mark::Mark { style: annot.style, color: annot.color, noted: !annot.note.is_empty() };
                        let offset = chunk.frame.min - chunk.position;
                        crate::view::inoink::highlight_mark::draw(fb, &rects, &region_rect, mark, colour, pixmap, offset);
                    }
                }

                if let Some(sel) = self.selection.as_ref() {
                    if let Some(text) = self.text.get(&chunk.location) {
                        let mut last_rect: Option<Rectangle> = None;
                        for word in text.iter().filter(|w| w.location >= sel.start && w.location <= sel.end) {
                            let rect = (word.rect * scale).to_rect() - chunk.frame.min + chunk.position;
                            if let Some(ref sel_rect) = rect.intersection(&region_rect) {
                                fb.invert_region(sel_rect);
                            }
                            if let Some(last) = last_rect {
                                if rect.max.y.min(last.max.y) - rect.min.y.max(last.min.y) > rect.height().min(last.height()) as i32 / 2 &&
                                   (last.max.x < rect.min.x || rect.max.x < last.min.x) {
                                    let space = if last.max.x < rect.min.x {
                                        rect![last.max.x, (last.min.y + rect.min.y) / 2,
                                              rect.min.x, (last.max.y + rect.max.y) / 2]
                                    } else {
                                        rect![rect.max.x, (last.min.y + rect.min.y) / 2,
                                              last.min.x, (last.max.y + rect.max.y) / 2]
                                    };
                                    if let Some(ref sel_rect) = space.intersection(&region_rect) {
                                        fb.invert_region(sel_rect);
                                    }
                                }
                            }
                            last_rect = Some(rect);
                        }
                    }
                }
            }
        }

        if self.article.is_some() {
            self.render_running_header(fb, &rect, fonts);
        }

        if self.info.reader.as_ref().map_or(false, |r| r.bookmarks.contains(&self.current_page)) {
            let dpi = CURRENT_DEVICE.dpi;
            let thickness = scale_by_dpi(3.0, dpi) as u16;
            let radius = mm_to_px(0.4, dpi) as i32 + thickness as i32;
            let center = pt!(self.rect.max.x - 5 * radius,
                             self.rect.min.y + 5 * radius);
            fb.draw_rounded_rectangle_with_border(&Rectangle::from_disk(center, radius),
                                                  &CornerSpec::Uniform(radius),
                                                  &BorderSpec { thickness, color: WHITE },
                                                  &BLACK);
        }
    }

    fn render_rect(&self, rect: &Rectangle) -> Rectangle {
        rect.intersection(&self.rect)
            .unwrap_or(self.rect)
    }

    fn resize(&mut self, rect: Rectangle, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        // The end-of-article popup is laid out for one orientation: rotating dismisses it.
        if let Some(index) = locate_by_id(self, ViewId::ArticleEnd) {
            self.children.remove(index);
        }
        let old_content = self.content_rect();
        let content = self.footer_options.content_rect(rect);
        if self.footer_options.enabled {
            self.resize_inoink_chrome(rect, old_content, content, hub, rq, context);
        } else if !self.children.is_empty() {
            let dpi = CURRENT_DEVICE.dpi;
            let thickness = scale_by_dpi(THICKNESS_MEDIUM, dpi) as i32;
            let (small_thickness, big_thickness) = halves(thickness);
            let (small_height, big_height) = (scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as i32,
                                              scale_by_dpi(BIG_BAR_HEIGHT, dpi) as i32);
            let mut floating_layer_start = 0;

            self.children.retain(|child| !child.is::<Menu>());

            if self.children[0].is::<TopBar>() {
                let top_bar_rect = rect![rect.min.x, rect.min.y,
                                         rect.max.x, small_height - small_thickness];
                self.children[0].resize(top_bar_rect, hub, rq, context);
                let separator_rect = rect![rect.min.x,
                                           small_height - small_thickness,
                                           rect.max.x,
                                           small_height + big_thickness];
                self.children[1].resize(separator_rect, hub, rq, context);
            } else if self.children[0].is::<Filler>() {
                let mut index = 1;
                if self.children[index].is::<SearchBar>() {
                    let sb_rect = rect![rect.min.x,
                                        rect.max.y - (3 * big_height + 2 * small_height) as i32 + big_thickness,
                                        rect.max.x,
                                        rect.max.y - (3 * big_height + small_height) as i32 - small_thickness];
                    self.children[index].resize(sb_rect, hub, rq, context);
                    self.children[index-1].resize(rect![rect.min.x, sb_rect.min.y - thickness,
                                                        rect.max.x, sb_rect.min.y],
                                                  hub, rq, context);
                    index += 2;
                }
                if self.children[index].is::<Keyboard>() {
                    let kb_rect = rect![rect.min.x,
                                        rect.max.y - (small_height + 3 * big_height) as i32 + big_thickness,
                                        rect.max.x,
                                        rect.max.y - small_height - small_thickness];
                    self.children[index].resize(kb_rect, hub, rq, context);
                    self.children[index+1].resize(rect![rect.min.x, kb_rect.max.y,
                                                        rect.max.x, kb_rect.max.y + thickness],
                                                  hub, rq, context);
                    let kb_rect = *self.children[index].rect();
                    self.children[index-1].resize(rect![rect.min.x, kb_rect.min.y - thickness,
                                                        rect.max.x, kb_rect.min.y],
                                                  hub, rq, context);
                    index += 2;
                }
                floating_layer_start = index;
            }

            if let Some(mut index) = locate::<BottomBar>(self) {
                floating_layer_start = index + 1;
                let separator_rect = rect![rect.min.x,
                                           rect.max.y - small_height - small_thickness,
                                           rect.max.x,
                                           rect.max.y - small_height + big_thickness];
                self.children[index-1].resize(separator_rect, hub, rq, context);
                let bottom_bar_rect = rect![rect.min.x,
                                            rect.max.y - small_height + big_thickness,
                                            rect.max.x,
                                            rect.max.y];
                self.children[index].resize(bottom_bar_rect, hub, rq, context);

                index -= 2;

                while index > 2 {
                    let bar_height = if self.children[index].is::<ToolBar>() {
                        2 * big_height
                    } else if self.children[index].is::<Keyboard>() {
                        3 * big_height
                    } else {
                        small_height
                    } as i32;

                    let y_max = self.children[index+1].rect().min.y;
                    let bar_rect = rect![rect.min.x,
                                         y_max - bar_height + thickness,
                                         rect.max.x,
                                         y_max];
                    self.children[index].resize(bar_rect, hub, rq, context);
                    let y_max = self.children[index].rect().min.y;
                    let sp_rect = rect![rect.min.x,
                                        y_max - thickness,
                                        rect.max.x,
                                        y_max];
                    self.children[index-1].resize(sp_rect, hub, rq, context);

                    index -= 2;
                }
            }

            for i in floating_layer_start..self.children.len() {
                self.children[i].resize(rect, hub, rq, context);
            }
        }

        match self.view_port.zoom_mode {
            ZoomMode::FitToWidth => {
                // Apply the scale change.
                let ratio = (content.width() as i32 - 2 * self.view_port.margin_width) as f32 /
                            (old_content.width() as i32 - 2 * self.view_port.margin_width) as f32;
                self.view_port.page_offset.y = (self.view_port.page_offset.y as f32 * ratio) as i32;
            },
            ZoomMode::Custom(_) => {
                // Keep the center still.
                self.view_port.page_offset += pt!(old_content.width() as i32 - content.width() as i32,
                                                  old_content.height() as i32 - content.height() as i32) / 2;
            },
            _ => (),
        }

        self.rect = rect;

        if self.reflowable {
            let font_size = self.info.reader.as_ref()
                                .and_then(|r| r.font_size)
                                .unwrap_or(context.settings.reader.font_size);
            let mut doc = self.doc.lock().unwrap();
            doc.layout(content.width(), content.height(), font_size, CURRENT_DEVICE.dpi);
            let anchor = anchor_offset(self.text_anchor, self.current_page);
            self.pages_count = doc.pages_count();
            let offset = anchor.min(self.pages_count.saturating_sub(1));
            if let Some(location) = doc.resolve_location(Location::Exact(offset)) {
                self.current_page = location;
            }
            if self.synthetic {
                self.text_anchor = Some((anchor, self.current_page));
            }
            self.text.clear();
        }

        self.cache.clear();
        self.update(Some(UpdateMode::Full), hub, rq, context);
    }

    fn might_rotate(&self) -> bool {
        self.search.is_none()
    }

    fn is_background(&self) -> bool {
        true
    }

    fn rect(&self) -> &Rectangle {
        &self.rect
    }

    fn rect_mut(&mut self) -> &mut Rectangle {
        &mut self.rect
    }

    fn children(&self) -> &Vec<Box<dyn View>> {
        &self.children
    }

    fn children_mut(&mut self) -> &mut Vec<Box<dyn View>> {
        &mut self.children
    }

    fn id(&self) -> Id {
        self.id
    }
}

/// At most `max` characters of `s`, with `...` when cut.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}...", cut.trim_end())
}
