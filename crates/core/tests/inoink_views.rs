//! Headless view and action behaviour: defaults, Done versus Mark read, undo, frozen bulk
//! selections and failure handling. Run through scripts/container-run.sh (links MuPDF).

use inoink::cache::{Cache, CacheConfig, Control};
use inoink::content::images::{Fetched, Fetcher};
use inoink::model::*;
use inoink::store::{ArticleRecord, Store};
use plato_core::battery::FakeBattery;
use plato_core::context::Context;
use plato_core::font::Fonts;
use plato_core::frontlight::LightLevels;
use plato_core::framebuffer::Pixmap;
use plato_core::settings::Settings;
use plato_core::view::inoink::actions::*;
use plato_core::view::inoink::home::InoInkHome;
use plato_core::view::inoink::row::{ArticleRow, RowMode};
use plato_core::geom::{Point, Rectangle};
use plato_core::gesture::GestureEvent as Gest;
use inoink::store::ListSpan;
use plato_core::view::EntryKind;
use plato_core::input::{ButtonCode, ButtonStatus, DeviceEvent};
use plato_core::geom::{CycleDir, Dir};
use plato_core::settings::{ButtonScheme, QueueTitles};
use plato_core::view::inoink::article_end::ArticleEnd;
use plato_core::view::inoink::article_bar::{ArticleBar, CommentsButton};
use plato_core::view::inoink::article_end::CONTINUE_GRACE;
use plato_core::gesture::GestureEvent;
use plato_core::view::common::locate_by_id;
use plato_core::view::reader::Reader;
use plato_core::view::inoink::state::{InoInk, ReadingQueue, Tab, Undo};
use plato_core::view::ViewId;
use plato_core::view::common::locate;
use plato_core::view::notification::Notification;
use plato_core::view::{EntryId, Event, RenderQueue, View};
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

struct NoNet;
impl Fetcher for NoNet {
    fn get(&self, _u: &url::Url, _m: usize) -> inoink::Result<Fetched> {
        Ok(Fetched { status: 404, ..Default::default() })
    }
}

fn rec(id: u64, ts: i64, starred: bool) -> ArticleRecord {
    let mut cats = vec!["user/1/state/com.google/reading-list".to_string()];
    if starred {
        cats.push("user/1/state/com.google/starred".into());
    }
    ArticleRecord {
        id,
        title: format!("Article {id}"),
        origin_stream: "feed/https://x.example/rss".into(),
        origin_title: "X".into(),
        canonical_url: format!("https://x.example/{id}"),
        timestamp_usec: ts,
        published: ts / 1_000_000,
        summary_html: format!("<p>Body {id}</p>"),
        raw_json: "{}".into(),
        categories: cats,
        ..Default::default()
    }
}

struct Env {
    _dir: tempfile::TempDir,
    context: Context,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
}

fn env() -> Env {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("inoink.db"), "local").unwrap();
        let cache = Cache::new(&dir.path().join("cache"), "local", CacheConfig::default());
        let ctl = Control::new(Arc::new(AtomicBool::new(false)));
        for (id, ts, starred) in [(1u64, 100i64, true), (2, 200, true), (3, 300, false), (4, 400, false)] {
            store.upsert_article(&rec(id, ts * 1_000_000, starred), 0).unwrap();
            cache.cache_article(&mut store, &NoNet, ArticleId(id), &ctl).unwrap();
        }
        store.checkpoint().unwrap();
    }
    let mut settings = Settings::default();
    settings.inoink.data_dir = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel();
    let inoink = InoInk::open(&settings.inoink, tx.clone(), false).unwrap();
    let fb = Box::new(Pixmap::new(1264, 1680, 3));
    let context = Context::new(fb, None, inoink, settings, Fonts::load().unwrap(), Box::new(FakeBattery::new()), Box::new(LightLevels::default()), Box::new(0u16));
    Env { _dir: dir, context, tx, rx }
}

fn rows(home: &InoInkHome) -> Vec<u64> {
    home.children()[4].children().iter().filter_map(|c| c.downcast_ref::<ArticleRow>()).map(|r| r.item.id.0).collect()
}

fn has_undo(e: &Env) -> bool {
    plato_core::view::inoink::manage::main_menu_entries(&e.context).into_iter().any(|k| matches!(k, EntryKind::Command(l, _) if l == "Undo last change"))
}

fn send(home: &mut InoInkHome, env: &mut Env, e: Event) {
    let mut bus = VecDeque::new();
    let mut rq = RenderQueue::new();
    home.handle_event(&e, &env.tx, &mut bus, &mut rq, &mut env.context);
}

#[test]
fn sandbox_refuses_online_and_ignores_local_credentials_and_sharing() {
    let e = env();
    let dir = &e.context.inoink.data_dir;
    std::fs::write(dir.join("preview-sandbox.json"), "not json").unwrap();
    std::fs::write(dir.join("credentials.json"), "invalid").unwrap();
    std::fs::write(dir.join("share.json"), "invalid").unwrap();
    std::fs::create_dir_all(dir.join("provision")).unwrap();
    std::fs::write(dir.join("provision/accounts.json"), r#"{"karakeep":{"url":"https://k","api_key":"k"}}"#).unwrap();
    let error = match InoInk::open(&e.context.settings.inoink, e.tx.clone(), true) {
        Err(error) => error,
        Ok(_) => panic!("sandbox must reject online startup"),
    };
    assert_eq!(error, "This preview sandbox is offline-only.");
    assert!(dir.join("provision/accounts.json").exists(), "the sandbox never imports accounts");
    assert_eq!(std::fs::read_to_string(dir.join("credentials.json")).unwrap(), "invalid");
    let offline = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert!(offline.sandbox);
    assert_eq!(offline.account, "local");
    assert!(offline.handle.is_none());
    assert!(offline.share.karakeep.is_none());

    // Valid credentials for a different account must also be ignored.
    std::fs::write(dir.join("credentials.json"), r#"{"client_id":"x","client_secret":"x","redirect_uri":"https://example.com","access_token":"x","refresh_token":"x","expires_at":0,"scope":"read","user_id":"other"}"#).unwrap();
    std::fs::write(dir.join("share.json"), r#"{"karakeep":{"url":"https://example.com","api_key":"x"}}"#).unwrap();
    let offline = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert_eq!(offline.account, "local");
    assert!(offline.handle.is_none());
    assert!(offline.share.karakeep.is_none());
    assert!(offline.store().unwrap().effective(ArticleId(1), &Membership::Starred).unwrap());
}

#[test]
fn sandbox_actions_persist_locally_and_sync_stays_offline() {
    let mut e = env();
    std::fs::write(e.context.inoink.data_dir.join("preview-sandbox.json"), "{}").unwrap();
    e.context.inoink = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    undo_done(&mut e.context).unwrap();
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Archived).unwrap());
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Starred).unwrap());
    apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    apply_article_action(&mut e.context, ArticleId(3), &ArticleAction::ToggleStar).unwrap();
    apply_article_action(&mut e.context, ArticleId(2), &ArticleAction::ToggleRead).unwrap();
    apply_bulk_action(&mut e.context, &[ArticleId(4)], BulkAction::MarkRead).unwrap();
    undo_done(&mut e.context).unwrap();
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(4), &Membership::Read).unwrap());
    assert_eq!(e.context.inoink.status_text(), "Snapshot sandbox · local changes only");
    assert!(!e.context.inoink.status_text().contains("to send"));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::SyncNow)));
    assert!(locate::<Notification>(&home).is_some());
    send(&mut home, &mut e, Event::Reseed);
    assert!(e.context.inoink.handle.is_none());
    e.context.inoink = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert!(e.context.inoink.handle.is_none());
    let store = e.context.inoink.store().unwrap();
    assert!(store.effective(ArticleId(1), &Membership::Archived).unwrap());
    assert!(!store.effective(ArticleId(1), &Membership::Starred).unwrap());
    assert!(store.effective(ArticleId(2), &Membership::Read).unwrap());
    assert!(store.effective(ArticleId(3), &Membership::Starred).unwrap());
    assert!(!store.effective(ArticleId(4), &Membership::Read).unwrap());
}

#[test]
fn opens_on_the_newsfeed_with_unread_only() {
    let mut e = env();
    assert_eq!(e.context.inoink.tab, Tab::Newsfeed);
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(rows(&home), vec![4, 3, 2, 1], "every article is unread; newest first");
    assert_eq!(home.visible_articles().len(), 4);
}

#[test]
fn tab_and_category_are_remembered() {
    let mut e = env();
    e.context.inoink.open_collection(Collection::Folder("X".into()));
    drop(e.context.inoink.store.take());
    let s = Store::open(&e.context.inoink.data_dir.join("inoink.db"), "local").unwrap();
    assert!(s.get_meta("ui_tab").unwrap().unwrap().contains("Browse"));
    assert!(s.get_meta("ui_collection").unwrap().unwrap().contains("Folder"));
    assert_eq!(s.get_meta("ui_picker").unwrap().as_deref(), Some("0"));
    drop(s);
    // Reopened: the folder's list in Browse, whose Back leads to the folders.
    let mut e2 = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert_eq!((e2.tab, e2.collection.clone(), e2.show_categories), (Tab::Browse, Collection::Folder("X".into()), false));
    e2.set_directory(plato_core::view::inoink::state::Directory::Feeds);
    let e3 = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert_eq!((e3.tab, e3.show_categories, e3.directory), (Tab::Browse, true, plato_core::view::inoink::state::Directory::Feeds));
}

#[test]
fn tapping_a_headline_in_the_newsfeed_saves_it() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::ArticleAction(ArticleId(3), ArticleAction::ToggleStar));
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(3), &Membership::Starred).unwrap());
    assert_eq!(rows(&home), vec![4, 3, 2, 1], "it stays in the list");
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(3), &Membership::Read).unwrap(), "saving does not mark it read");
}

#[test]
fn read_later_shows_starred_newest_first() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert_eq!(rows(&home), vec![2, 1]);
}

#[test]
fn one_page_of_read_later_draws_one_solid_segment_below_the_chips() {
    use plato_core::view::inoink::page_progress::PageProgress;
    let mut e = env();
    e.context.inoink.set_tab(Tab::Saved);
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut RenderQueue::new(), &mut e.context);
    assert_eq!(home.page_status(), (1, 1, false));
    assert!(chip_labels(&home).is_some());
    let band = home.child(locate::<PageProgress>(&home).expect("page indicator"));
    let rect = *band.rect();
    let mut fb = Pixmap::new(rect.max.x as u32, rect.max.y as u32, 1);
    band.render(&mut fb, rect, &mut e.context.fonts);
    let dpi = f32::from(plato_core::device::CURRENT_DEVICE.dpi);
    let inset = (38.0 * dpi / 300.0).round() as i32;
    let y = rect.max.y - (16.0 * dpi / 300.0).round() as i32;
    for x in rect.min.x..rect.max.x {
        let inside = (rect.min.x + inset..rect.max.x - inset).contains(&x);
        assert_eq!(fb.get_pixel(x as u32, y as u32).gray(), if inside { 0 } else { 255 }, "x={x}");
    }
}

#[test]
fn opening_builds_a_reading_queue() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::OpenArticle(ArticleId(4)));
    let q = e.context.inoink.queue.clone().expect("a queue");
    assert_eq!(q.ids.iter().map(|i| i.0).collect::<Vec<_>>(), vec![4, 3, 2, 1]);
    assert_eq!(q.next_after(ArticleId(4)), Some(ArticleId(3)));
    assert_eq!(q.position(ArticleId(3)), Some((2, 4)));
    assert_eq!(q.next_after(ArticleId(1)), None);
    assert!(!q.read_later);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    send(&mut home, &mut e, Event::OpenArticle(ArticleId(2)));
    assert!(e.context.inoink.queue.clone().unwrap().read_later);
}

#[test]
fn end_of_unread_marks_only_seen_unstarred() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::SeenUnmarked))));
    assert_eq!(home.selected_articles(), Some(vec![ArticleId(3), ArticleId(4)]));
    // A new article arrives after the selection was made and before Read.
    e.context.inoink.store_mut().unwrap().upsert_article(&rec(5, 500_000_000, false), 0).unwrap();
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::BulkApply(BulkAction::MarkRead))));
    assert_eq!(home.selected_articles(), None, "applying leaves selection mode");
    let st = e.context.inoink.store().unwrap();
    // 1 and 2 are starred in the fixtures and stay unread; 3 and 4 were seen and unstarred.
    assert!(st.effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(1), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(5), &Membership::Read).unwrap(), "the newcomer was never seen");
}

#[test]
fn categories_list_folders_in_inoreader_order() {
    let mut e = env();
    {
        let st = e.context.inoink.store_mut().unwrap();
        let tag = |n: &str, sid: &str| inoink::store::TagInfo { id: format!("user/-/label/{n}"), kind: "folder".into(), sort_id: sid.into() };
        st.replace_tags(&[tag("Alpha", "00000001"), tag("Beta", "00000002")]).unwrap();
        st.set_stream_order(STATE_ROOT, "0000000200000001").unwrap();
    }
    e.context.inoink.set_tab(Tab::Browse);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let labels = home.category_labels();
    assert_eq!(&labels[..2], &["Beta", "Alpha"]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::CategorySort(CategorySort::Name))));
    assert_eq!(&home.category_labels()[..2], &["Alpha", "Beta"]);
    assert_eq!(e.context.inoink.category_sort(), CategorySort::Name, "the choice is remembered");
}

#[test]
fn archive_moves_to_the_archive_without_touching_read_and_can_be_undone_while_mark_read_keeps_the_star() {
    let mut e = env();
    let out = apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    assert!(out.close);
    let st = e.context.inoink.store().unwrap();
    assert!(!st.effective(ArticleId(1), &Membership::Read).unwrap(), "read state is untouched");
    assert!(!st.effective(ArticleId(1), &Membership::Starred).unwrap());
    assert!(st.effective(ArticleId(1), &Membership::Archived).unwrap());
    assert!(e.context.inoink.last_undo.is_some());

    undo_done(&mut e.context).unwrap();
    let st = e.context.inoink.store().unwrap();
    assert!(!st.effective(ArticleId(1), &Membership::Archived).unwrap());
    assert!(st.effective(ArticleId(1), &Membership::Starred).unwrap());

    apply_article_action(&mut e.context, ArticleId(2), &ArticleAction::ToggleRead).unwrap();
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(2), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(2), &Membership::Starred).unwrap(), "Mark read preserves the star");
}

#[test]
fn opening_does_not_mark_read_and_leases_the_version() {
    let mut e = env();
    match open_article(&mut e.context, ArticleId(3)) {
        OpenResult::Ready(a) => {
            assert!(a.path.is_file());
            assert!(e.context.inoink.store().unwrap().is_leased(ArticleId(3)).unwrap());
            release_article(&mut e.context, a.id, a.version);
            assert!(!e.context.inoink.store().unwrap().is_leased(ArticleId(3)).unwrap());
        }
        _ => panic!("cached article should open"),
    }
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(e.context.inoink.store().unwrap().seen_at(ArticleId(3)).unwrap().is_some(), "opening counts as seen");
    // An article that was never downloaded cannot open offline.
    e.context.inoink.store_mut().unwrap().upsert_article(&rec(9, 900_000_000, false), 0).unwrap();
    assert!(matches!(open_article(&mut e.context, ArticleId(9)), OpenResult::Unavailable(_)));
}

#[test]
fn a_failed_save_changes_nothing_and_says_so() {
    let mut e = env();
    e.context.inoink.usb_share(); // the database is closed while storage is shared
    let r = apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::ToggleStar);
    assert_eq!(r.unwrap_err(), "Could not save change");
    e.context.inoink.usb_unshare();
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Starred).unwrap());
}

#[test]
fn marking_a_list_read_uses_a_frozen_selection() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::List))));
    assert_eq!(home.selected_articles().map(|v| v.len()), Some(4));
    // A new article arrives after the selection was made and before Read.
    e.context.inoink.store_mut().unwrap().upsert_article(&rec(5, 500_000_000, false), 0).unwrap();
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::BulkApply(BulkAction::MarkRead))));
    let st = e.context.inoink.store().unwrap();
    for id in 1..=4 {
        assert!(st.effective(ArticleId(id), &Membership::Read).unwrap(), "#{id} in the frozen scope");
    }
    assert!(!st.effective(ArticleId(5), &Membership::Read).unwrap(), "the newcomer is untouched");
    assert!(st.effective(ArticleId(1), &Membership::Starred).unwrap(), "stars are kept");
}

fn new_rows(home: &InoInkHome) -> Vec<(u64, bool)> {
    home.children()[4].children().iter().filter_map(|c| c.downcast_ref::<ArticleRow>()).map(|r| (r.item.id.0, r.item.new)).collect()
}

#[test]
fn new_marks_last_for_the_visit() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(new_rows(&home), vec![(4, true), (3, true), (2, true), (1, true)], "never seen before this visit");
    // Changing the view (or a sync refresh) reloads the list without starting a new visit.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ViewSort(ArticleSort::Oldest))));
    assert_eq!(new_rows(&home), vec![(1, true), (2, true), (3, true), (4, true)], "still new while the visit lasts");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ViewSort(ArticleSort::Newest))));
    std::thread::sleep(std::time::Duration::from_millis(2));
    e.context.inoink.store_mut().unwrap().upsert_article(&rec(5, 500_000_000, false), 0).unwrap();
    // Back from an article (or awake again): a new visit.
    send(&mut home, &mut e, Event::Reseed);
    assert_eq!(new_rows(&home), vec![(5, true), (4, false), (3, false), (2, false), (1, false)]);
}

#[test]
fn selection_toggles_ranges_and_applies_with_undo() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let sel = |home: &mut InoInkHome, e: &mut Env, entry: InoInkEntry| send(home, e, Event::Select(EntryId::InoInk(entry)));
    let children = home.children().len();
    assert!(!has_undo(&e));
    sel(&mut home, &mut e, InoInkEntry::Select(SelectPreset::None));
    assert_eq!(home.selected_articles(), Some(vec![]));
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    sel(&mut home, &mut e, InoInkEntry::ToggleSelected(ArticleId(4)));
    sel(&mut home, &mut e, InoInkEntry::SelectRangeTo(ArticleId(2)));
    assert_eq!(home.selected_articles(), Some(vec![ArticleId(2), ArticleId(3), ArticleId(4)]));
    sel(&mut home, &mut e, InoInkEntry::ToggleSelected(ArticleId(3)));
    assert_eq!(home.selected_articles(), Some(vec![ArticleId(2), ArticleId(4)]));
    let ticked: Vec<u64> = home.children()[4].children().iter().filter_map(|c| c.downcast_ref::<ArticleRow>()).filter(|r| r.is_selected()).map(|r| r.item.id.0).collect();
    assert_eq!(ticked, vec![4, 2], "the rows show it");
    sel(&mut home, &mut e, InoInkEntry::BulkApply(BulkAction::MarkRead));
    assert_eq!(e.context.inoink.refills, 1, "a bulk mark-read asks for a refill");
    {
        let st = e.context.inoink.store().unwrap();
        assert!(st.effective(ArticleId(2), &Membership::Read).unwrap());
        assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
        assert!(!st.effective(ArticleId(3), &Membership::Read).unwrap());
    }
    assert!(matches!(e.context.inoink.last_undo, Some(Undo::Bulk(_))));
    assert!(has_undo(&e));
    assert!(locate::<Notification>(&home).is_none());
    assert_eq!(home.children().len(), children);
    assert_eq!(rows(&home), vec![3, 1]);
    sel(&mut home, &mut e, InoInkEntry::UndoDone);
    assert!(!has_undo(&e));
    assert!(locate::<Notification>(&home).is_none());
    assert_eq!(home.children().len(), children);
    let st = e.context.inoink.store().unwrap();
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(4), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(2), &Membership::Starred).unwrap(), "the star is untouched");
}

#[test]
fn changing_tab_cancels_selection_and_the_row_menu_starts_one() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::None))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert_eq!(home.selected_articles(), None);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::One(ArticleId(2))))));
    assert_eq!(home.selected_articles(), Some(vec![ArticleId(2)]));
}

#[test]
fn tags_are_added_and_removed_individually() {
    let mut e = env();
    apply_article_action(&mut e.context, ArticleId(3), &ArticleAction::AddTag("later".into())).unwrap();
    apply_article_action(&mut e.context, ArticleId(3), &ArticleAction::AddTag("work".into())).unwrap();
    apply_article_action(&mut e.context, ArticleId(3), &ArticleAction::RemoveTag("later".into())).unwrap();
    assert_eq!(e.context.inoink.store().unwrap().effective_labels(ArticleId(3)).unwrap(), vec!["work".to_string()]);
    assert!(apply_article_action(&mut e.context, ArticleId(3), &ArticleAction::AddTag("  ".into())).is_err());
}

fn drive(reader: &mut Reader, e: &mut Env, evt: Event) {
    let mut bus = VecDeque::new();
    let mut rq = RenderQueue::new();
    plato_core::view::handle_event(reader, &evt, &e.tx, &mut bus, &mut rq, &mut e.context);
    while let Some(b) = bus.pop_front() {
        plato_core::view::handle_event(reader, &b, &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context);
    }
}

fn requested_next(e: &Env) -> Option<ArticleId> {
    let mut next = None;
    while let Ok(evt) = e.rx.try_recv() {
        if let Event::OpenNext(id) = evt {
            next = Some(id);
        }
    }
    next
}

fn sent(e: &Env) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(evt) = e.rx.try_recv() {
        out.push(evt);
    }
    out
}

fn opens(evts: &[Event]) -> Vec<ArticleId> {
    evts.iter().filter_map(|e| if let Event::OpenNext(id) = e { Some(*id) } else { None }).collect()
}

fn swipe_v(y0: i32, y1: i32) -> Event {
    Event::Gesture(GestureEvent::Swipe { dir: if y1 < y0 { Dir::North } else { Dir::South }, start: plato_core::geom::Point::new(632, y0), end: plato_core::geom::Point::new(632, y1) })
}

fn swipe_h(x0: i32, x1: i32) -> Event {
    Event::Gesture(GestureEvent::Swipe { dir: if x1 < x0 { Dir::West } else { Dir::East }, start: plato_core::geom::Point::new(x0, 800), end: plato_core::geom::Point::new(x1, 800) })
}

fn open(e: &mut Env, ids: &[u64], read_later: bool, id: u64) -> Reader {
    e.context.inoink.queue = Some(ReadingQueue { ids: ids.iter().map(|i| ArticleId(*i)).collect(), read_later, label: if read_later { "Read later" } else { "Newsfeed" }.into() });
    let OpenResult::Ready(article) = open_article(&mut e.context, ArticleId(id)) else { panic!("cached article should open") };
    let mut reader = Reader::new_article(e.context.fb.rect(), &article, &e.tx, &mut e.context).expect("reader");
    drive(&mut reader, e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    reader
}

fn press(code: ButtonCode, status: ButtonStatus) -> Event {
    Event::Device(DeviceEvent::Button { time: 0.0, code, status })
}

#[test]
fn paging_past_the_last_page_shows_the_end_popup() {
    let mut e = env();
    let mut reader = open(&mut e, &[2, 1], true, 2);
    drive(&mut reader, &mut e, swipe_h(1000, 200));
    assert!(opens(&sent(&e)).is_empty());
    assert!(locate_by_id(&reader, ViewId::ArticleEnd).is_some());
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(2), &Membership::Starred).unwrap(), "still saved for later");
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap(), "not marked read");
}

fn end_popup(reader: &Reader) -> &ArticleEnd {
    let i = locate_by_id(reader, ViewId::ArticleEnd).expect("end popup");
    reader.children()[i].downcast_ref::<ArticleEnd>().unwrap()
}

#[test]
fn a_tap_outside_the_end_popup_closes_it() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_h(1000, 200));
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(Point::new(20, 840))));
    assert!(locate_by_id(&reader, ViewId::ArticleEnd).is_none());
    assert!(opens(&sent(&e)).is_empty());
}

#[test]
fn holding_forward_opens_the_next_article_on_release() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    sent(&e);
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::HoldButtonShort(ButtonCode::Forward)));
    assert!(opens(&sent(&e)).is_empty());
    drive(&mut reader, &mut e, press(ButtonCode::Forward, ButtonStatus::Released));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
}

#[test]
fn holding_back_opens_the_previous_article() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 3);
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::HoldButtonShort(ButtonCode::Backward)));
    drive(&mut reader, &mut e, press(ButtonCode::Backward, ButtonStatus::Released));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(4)]);
    assert!(!e.context.inoink.open_at_end);
}

#[test]
fn swiping_up_opens_the_next_article() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(4), &Membership::Read).unwrap());
}

#[test]
fn a_short_vertical_swipe_does_nothing() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    sent(&e);
    drive(&mut reader, &mut e, swipe_v(900, 700));
    assert!(sent(&e).iter().all(|evt| !matches!(evt, Event::OpenNext(_) | Event::Back)));
}

#[test]
fn swiping_down_returns_to_the_previous_article_where_it_was_left() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 3);
    drive(&mut reader, &mut e, swipe_v(600, 1400));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(4)]);
    assert!(!e.context.inoink.open_at_end);
}

#[test]
fn swiping_down_on_the_first_article_says_so() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_v(600, 1400));
    assert!(opens(&sent(&e)).is_empty());
    assert!(reader.children().iter().any(|c| c.downcast_ref::<plato_core::view::notification::Notification>().is_some()));
}

#[test]
fn a_new_toast_replaces_the_old_one_below_the_top_bar() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_v(600, 1400));
    drive(&mut reader, &mut e, swipe_v(600, 1400));
    let toasts: Vec<_> = reader.children().iter().filter(|c| c.is::<Notification>()).collect();
    assert_eq!(toasts.len(), 1, "one toast at a time");
    let r = *toasts[0].rect();
    assert_eq!(r.min.x, (1264 - r.width() as i32) / 2, "centred");
    assert!(r.min.y < 1680 / 4, "near the top");
}

#[test]
fn after_the_last_article_you_are_back_at_the_list() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 3);
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    let evts = sent(&e);
    assert!(opens(&evts).is_empty());
    assert!(evts.iter().any(|e| matches!(e, Event::Back)));
}

#[test]
fn a_second_request_while_the_first_opens_is_ignored() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3, 2], false, 4);
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
}

#[test]
fn tapping_the_title_or_its_padding_does_not_navigate() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, Event::Toggle(ViewId::TopBottomBars));
    let bar = reader.child(locate::<ArticleBar>(&reader).expect("bar"));
    let r = *bar.rect();
    let location = reader.location();
    sent(&e);
    for x in [r.min.x, r.min.x + r.height() as i32 / 2, r.min.x + 3 * r.height() as i32] {
        let tap = Event::Gesture(GestureEvent::Tap(Point::new(x, r.center().y)));
        let mut bus = VecDeque::new();
        assert!(plato_core::view::handle_event(&mut reader, &tap, &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context));
        assert!(bus.is_empty() && sent(&e).is_empty());
        assert_eq!(reader.location(), location);
        assert!(locate::<ArticleBar>(&reader).is_some());
    }
}

#[test]
fn an_extracted_original_reopens_the_article_at_the_start() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    sent(&e);
    let hash = e.context.inoink.store().unwrap().latest_version(ArticleId(4)).unwrap().unwrap().hash;
    let pos = ReadingPosition { content_hash: hash, offset: 7, anchor: String::new(), font_size: None };
    e.context.inoink.store_mut().unwrap().save_position(ArticleId(4), &pos).unwrap();
    drive(&mut reader, &mut e, Event::Sync(inoink::runtime::Update::Extracted(ArticleId(4), Ok(DownloadState::Complete))));
    let evts = sent(&e);
    assert!(evts.iter().any(|ev| matches!(ev, Event::ShowDocument(ArticleId(4), DocKind::Article))));
    assert!(!reader.children().iter().any(|c| c.is::<Notification>()), "no toast");
    assert!(e.context.inoink.open_at_start);
    let OpenResult::Ready(a) = open_article(&mut e.context, ArticleId(4)) else { panic!("cached") };
    assert_eq!(a.offset, None, "starts at the top of the new text");
    assert!(!e.context.inoink.open_at_start, "the flag is taken");
    let OpenResult::Ready(a) = open_article(&mut e.context, ArticleId(4)) else { panic!("cached") };
    assert_eq!(a.offset, Some(7), "later opens resume");
}

#[test]
fn swiping_back_on_the_first_page_opens_the_previous_article_on_its_last_page() {
    let mut e = env();
    e.context.inoink.queue = Some(ReadingQueue { ids: vec![ArticleId(4), ArticleId(3)], read_later: false, label: "Newsfeed".into() });
    let OpenResult::Ready(article) = open_article(&mut e.context, ArticleId(3)) else { panic!("cached article should open") };
    let mut reader = Reader::new_article(e.context.fb.rect(), &article, &e.tx, &mut e.context).expect("reader");
    drive(&mut reader, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    let back = Event::Gesture(GestureEvent::Swipe { dir: plato_core::geom::Dir::East, start: plato_core::geom::Point::new(200, 800), end: plato_core::geom::Point::new(1000, 800) });
    drive(&mut reader, &mut e, back);
    assert_eq!(requested_next(&e), Some(ArticleId(4)), "the previous article of the list");
    assert!(e.context.inoink.open_at_end);
    let OpenResult::Ready(prev) = open_article(&mut e.context, ArticleId(4)) else { panic!("cached article should open") };
    assert_eq!(prev.offset, Some(usize::MAX), "opens on the last page");
    assert!(!e.context.inoink.open_at_end, "the flag is taken");
    assert!(!reader.children().iter().any(|c| c.downcast_ref::<plato_core::view::notification::Notification>().is_some()), "no popup");
}

/// Adds articles 100..140 (every third one read) and pages through the list: every page must
/// report the same total, and the last page must be the total.
fn pages_are_counted(group: Option<ArticleGroup>) {
    let mut e = env();
    {
        let st = e.context.inoink.store_mut().unwrap();
        for id in 100u64..140 {
            st.upsert_article(&rec(id, id as i64 * 1_000_000, false), 0).unwrap();
            if id % 3 == 0 {
                st.apply_intent(ArticleId(id), &Membership::Read, true).unwrap();
            }
        }
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    if let Some(g) = group {
        send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UnreadOnly(false))));
        send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ViewGroup(g))));
    }
    let (first, total, _) = home.page_status();
    assert_eq!(first, 1);
    assert!(total > 1, "40 articles take several pages");
    let mut seen = 1;
    loop {
        send(&mut home, &mut e, Event::Page(CycleDir::Next));
        let (page, t, _) = home.page_status();
        assert_eq!(t, total, "page {page}");
        if page == seen {
            break;
        }
        seen = page;
    }
    assert_eq!(seen, total, "the last page is the total");
}

#[test]
fn list_pages_are_counted_exactly() {
    pages_are_counted(None);
}

#[test]
fn grouped_list_pages_are_counted_exactly() {
    pages_are_counted(Some(ArticleGroup::Unread));
}

#[test]
fn categories_show_their_page_count() {
    let mut e = env();
    e.context.inoink.set_tab(Tab::Browse);
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(home.page_status(), (1, 1, false));
}

fn add_long_article(e: &mut Env, id: u64) {
    let mut r = rec(id, 900_000_000 + id as i64, false);
    r.summary_html = "<p>Paragraph of a long article for paging tests.</p>".repeat(300);
    let ino = &mut e.context.inoink;
    let store = ino.store.as_mut().unwrap();
    store.upsert_article(&r, 0).unwrap();
    ino.cache.cache_article(store, &NoNet, ArticleId(id), &Control::new(Arc::new(AtomicBool::new(false)))).unwrap();
}

fn has_bar(reader: &Reader) -> bool {
    reader.children().iter().any(|c| c.downcast_ref::<ArticleBar>().is_some())
}

#[test]
fn the_title_stays_in_the_top_margin_after_the_first_page() {
    let mut e = env();
    add_long_article(&mut e, 9);
    e.context.inoink.open_at_end = true;
    let mut reader = open(&mut e, &[9], false, 9);
    assert!(!has_bar(&reader));
    assert_eq!(reader.running_header().as_deref(), Some("Article 9"));
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(plato_core::geom::Point::new(100, 840))));
    assert_eq!(reader.running_header().as_deref(), Some("Article 9"));
}

#[test]
fn the_comments_top_margin_names_the_thread() {
    use inoink::content::discussion::{render_comments, Comment, Discussion, Site, Thread};
    let mut e = env();
    let words: String = (0..5000).map(|i| format!("word{i} ")).collect();
    let comments = ["a", "b", "c"].iter().map(|a| Comment { author: a.to_string(), html: format!("<p>{words}</p>"), time: 1794000000, depth: 0 }).collect();
    let thread = Thread { title: "T".into(), count: 3, comments, ..Default::default() };
    let page = render_comments(&thread, &Discussion { site: Site::HackerNews, id: "1".into() }, "T", 1794003600);
    let path = e._dir.path().join("comments-test.html");
    std::fs::write(&path, page.html).unwrap();
    let mk = |offset| OpenArticle { id: ArticleId(4), path: path.clone(), version: 0, content_hash: "comments:1".into(), offset, kind: DocKind::Comments };
    let reader = Reader::new_article(e.context.fb.rect(), &mk(Some(usize::MAX)), &e.tx, &mut e.context).expect("reader");
    assert_eq!(reader.running_header().as_deref(), Some("Thread 3 of 3"));
    let reader = Reader::new_article(e.context.fb.rect(), &mk(None), &e.tx, &mut e.context).expect("reader");
    assert_eq!(reader.running_header().as_deref(), None, "the first page has the page's own heading");
}

#[test]
fn an_article_opened_at_its_start_shows_no_bar() {
    let mut e = env();
    let reader = open(&mut e, &[4, 3], false, 4);
    assert!(!has_bar(&reader));
    assert_eq!(reader.running_header().as_deref(), None, "the first page has the article's own heading");
}

#[test]
fn with_inverted_buttons_swiping_down_opens_the_next_article() {
    let mut e = env();
    e.context.settings.button_scheme = ButtonScheme::Inverted;
    let mut reader = open(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_v(600, 1400));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
}

#[test]
fn a_slanted_upward_swipe_still_opens_the_next_article() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    let p = plato_core::geom::Point::new;
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::SlantedSwipe { dir: plato_core::geom::DiagDir::NorthEast, start: p(500, 1400), end: p(800, 700) }));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
}

#[test]
fn a_stalled_download_blocks_briefly_then_gives_way() {
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    e.context.inoink.opening = Some((ArticleId(9), plato_core::view::inoink::state::OpenMode::Replace));
    e.context.inoink.opening_at = Some(std::time::Instant::now());
    sent(&e);
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    assert!(opens(&sent(&e)).is_empty());
    assert!(reader.children().iter().any(|c| c.downcast_ref::<plato_core::view::notification::Notification>().is_some()));

    let mut reader = open(&mut e, &[4, 3], false, 4);
    e.context.inoink.opening = Some((ArticleId(9), plato_core::view::inoink::state::OpenMode::Replace));
    e.context.inoink.opening_at = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(11));
    sent(&e);
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
    assert!(e.context.inoink.opening.is_none());
}

#[test]
fn no_prefetch_without_a_sync_worker() {
    let mut e = env();
    let _reader = open(&mut e, &[4, 3, 2], false, 3);
    assert!(e.context.inoink.prefetched.is_empty());
}

fn has_dialog(home: &InoInkHome) -> bool {
    locate_by_id(home, ViewId::ConfirmDialog).is_some()
}

#[test]
fn mark_all_read_updates_the_page_count_at_once() {
    let mut e = env();
    for id in 100u64..170 {
        e.context.inoink.store_mut().unwrap().upsert_article(&rec(id, id as i64 * 1_000_000, false), 0).unwrap();
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let (_, pages, _) = home.page_status();
    assert!(pages >= 4, "{pages}");
    send(&mut home, &mut e, Event::Page(CycleDir::Next));
    send(&mut home, &mut e, Event::Page(CycleDir::Next));
    assert_eq!(home.page_status().0, 3);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkRead(ListSpan::All))));
    let mut rq = RenderQueue::new();
    home.handle_event(&Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::All))), &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context);
    // At once, before any word from the worker: the two saved articles on one page.
    assert_eq!(rows(&home), vec![2, 1]);
    assert_eq!((home.page_status().0, home.page_status().1), (1, 1));
    let footer = *home.children()[6].rect();
    assert!(rq.values().flatten().any(|(_, r)| *r == footer), "the footer, with its page number, is redrawn");
    // A sync that brings nothing new leaves it as it is.
    send(&mut home, &mut e, Event::Sync(inoink::runtime::Update::ArticlesChanged));
    assert_eq!((home.page_status().0, home.page_status().1), (1, 1));
    assert_eq!(rows(&home), vec![2, 1]);
    // A refill that brings articles counts them.
    for id in 200u64..270 {
        e.context.inoink.store_mut().unwrap().upsert_article(&rec(id, id as i64 * 1_000_000, false), 0).unwrap();
    }
    send(&mut home, &mut e, Event::Sync(inoink::runtime::Update::ArticlesChanged));
    assert_eq!(home.page_status().0, 1);
    assert!(home.page_status().1 >= 3, "{:?}", home.page_status());
}

#[test]
fn marking_part_of_the_list_read_keeps_the_page() {
    let mut e = env();
    for id in 100u64..140 {
        e.context.inoink.store_mut().unwrap().upsert_article(&rec(id, id as i64 * 1_000_000, false), 0).unwrap();
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Page(CycleDir::Next));
    let first = rows(&home)[0];
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::From(ArticleId(first))))));
    assert_eq!(home.page_status().0, 2, "a partial mark keeps the page (the saved articles are on it)");
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert!(rows(&home).len() > 2);
    let last_shown = *rows(&home).last().unwrap();
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::UpTo(ArticleId(last_shown))))));
    assert_eq!(home.page_status().0, 1);
}

#[test]
fn mark_all_read_asks_first_and_skips_saved() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkRead(ListSpan::All))));
    assert!(has_dialog(&home), "it asks first");
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(3), &Membership::Read).unwrap());
    assert_eq!(home.selected_articles(), None, "no selection mode");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::All))));
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(1), &Membership::Read).unwrap(), "saved stays unread");
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap());
    assert!(matches!(e.context.inoink.last_undo, Some(Undo::Bulk(_))));
    assert!(locate::<Notification>(&home).is_none());
    assert_eq!(e.context.inoink.refills, 1);
}

#[test]
fn mark_read_up_to_and_from_here_follow_the_list() {
    let mut e = env();
    e.context.inoink.store_mut().unwrap().upsert_article(&rec(5, 500_000_000, false), 0).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(rows(&home), vec![5, 4, 3, 2, 1]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::UpTo(ArticleId(4))))));
    {
        let st = e.context.inoink.store().unwrap();
        assert!(st.effective(ArticleId(5), &Membership::Read).unwrap());
        assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
        assert!(!st.effective(ArticleId(3), &Membership::Read).unwrap());
    }
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UndoDone)));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmMarkRead(ListSpan::From(ArticleId(4))))));
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(5), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(1), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap());
}

#[test]
fn the_end_card_marks_in_one_tap() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkSeenRead)));
    assert!(!has_dialog(&home));
    assert_eq!(home.selected_articles(), None);
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(st.effective(ArticleId(4), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(1), &Membership::Read).unwrap());
    assert!(!st.effective(ArticleId(2), &Membership::Read).unwrap());
    assert_eq!(e.context.inoink.refills, 1);
}

#[test]
fn row_menu_offers_mark_read_up_to_here_except_in_read_later() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let item = e.context.inoink.store().unwrap().query_articles(&ArticleQuery { collection: Some(Collection::All), limit: 1, ..Default::default() }).unwrap().items[0].clone();
    let labels = |home: &InoInkHome, e: &Env| -> Vec<String> {
        home.row_menu_entries(&item, &e.context).into_iter().filter_map(|k| if let EntryKind::Command(l, _) = k { Some(l) } else { None }).collect()
    };
    let l = labels(&home, &e);
    assert!(l.contains(&"Mark read up to here".to_string()) && l.contains(&"Mark read from here down".to_string()), "{l:?}");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    let l = labels(&home, &e);
    assert!(!l.contains(&"Mark read up to here".to_string()) && !l.contains(&"Mark read from here down".to_string()), "{l:?}");
}

#[test]
fn comments_button_toggles_documents() {
    let mut e = env();
    let rect = Rectangle::new(Point::new(100, 20), Point::new(280, 140));
    for current in [DocKind::Article, DocKind::Comments] {
        let other = if current == DocKind::Article { DocKind::Comments } else { DocKind::Article };
        let mut button = CommentsButton::new(rect, ArticleId(42), current, Some(3));
        for y in [20, 80, 139] {
            let mut bus = VecDeque::new();
            let mut rq = RenderQueue::new();
            assert!(button.handle_event(&Event::Gesture(Gest::Tap(Point::new(150, y))), &e.tx, &mut bus, &mut rq, &mut e.context));
            assert!(matches!(bus.pop_front(), Some(Event::ShowDocument(ArticleId(42), k)) if k == other));
            assert!(bus.is_empty());
        }
        let mut bus = VecDeque::new();
        let mut rq = RenderQueue::new();
        assert!(button.handle_event(&Event::Gesture(Gest::HoldFingerShort(Point::new(150, 80), 0)), &e.tx, &mut bus, &mut rq, &mut e.context));
        assert!(!button.handle_event(&Event::Gesture(Gest::Tap(Point::new(99, 80))), &e.tx, &mut bus, &mut rq, &mut e.context));
        assert!(bus.is_empty());
    }
}

#[test]
fn comments_button_shows_count_and_article_return() {
    let mut e = env();
    let rect = Rectangle::new(Point::new(50, 20), Point::new(230, 140));
    let render = |e: &mut Env, current: DocKind, count: Option<u32>, image: &mut Pixmap| {
        CommentsButton::new(rect, ArticleId(42), current, count).render(image, rect, &mut e.context.fonts);
    };
    let dark = |image: &Pixmap| (0..160).flat_map(|y| (0..300).map(move |x| (x, y))).filter(|&(x, y)| image.get_pixel(x, y).gray() < 128).count();
    let mut outline = Pixmap::new(300, 160, 3);
    render(&mut e, DocKind::Article, Some(42), &mut outline);
    let mut back = Pixmap::new(300, 160, 3);
    render(&mut e, DocKind::Comments, Some(42), &mut back);
    let mut back_no_count = Pixmap::new(300, 160, 3);
    render(&mut e, DocKind::Comments, None, &mut back_no_count);
    let mut bare = Pixmap::new(300, 160, 3);
    render(&mut e, DocKind::Article, None, &mut bare);
    for img in [&outline, &back, &bare] {
        for y in 0..160 {
            for x in 0..300 {
                if !rect.includes(Point::new(x as i32, y as i32)) {
                    assert_eq!(img.get_pixel(x, y).gray(), 255, "write outside at {x},{y}");
                }
            }
        }
    }
    assert!(dark(&outline) > dark(&bare), "the count adds ink");
    assert!(dark(&bare) > 0 && dark(&back) > 0);
    assert_eq!(back.data, back_no_count.data, "the article button shows no count");
    assert_ne!(back.data, bare.data, "a different icon on the comments");
    render(&mut e, DocKind::Comments, Some(42), &mut outline);
    assert_eq!(outline.data, back.data, "switching clears the old state");
}

#[test]
fn the_reader_title_runs_up_to_the_first_button() {
    use plato_core::font::{font_from_style, TITLE_STYLE};
    use plato_core::view::label::Label;
    let mut e = env();
    let dpi = plato_core::device::CURRENT_DEVICE.dpi;
    let em = font_from_style(&mut e.context.fonts, &TITLE_STYLE, dpi).em() as i32;
    let bar_rect = Rectangle::new(Point::new(0, 0), Point::new(1264, 121));
    for switch in [None, Some((DocKind::Article, Some(42)))] {
        let probe = ArticleBar::new(bar_rect, ArticleId(42), String::new(), false, switch, &mut e.context);
        let r = *probe.children().iter().filter_map(|c| c.downcast_ref::<Label>()).min_by_key(|l| l.rect().min.x).unwrap().rect();
        let width = r.width() as i32;
        // The longest title that fits with a quarter em to spare: it used to lose its end.
        let mut fits = String::new();
        for c in "Typography of a reading bar ".chars().cycle() {
            let mut t = fits.clone();
            t.push(c);
            if font_from_style(&mut e.context.fonts, &TITLE_STYLE, dpi).plan(&t, None, None).width > width - em / 4 {
                break;
            }
            fits = t;
        }
        assert!(font_from_style(&mut e.context.fonts, &TITLE_STYLE, dpi).plan(&fits, None, None).width > width - em, "{switch:?}: the probe needs the last em");
        for (title, whole) in [(fits.clone(), true), (fits.repeat(3), false)] {
            let bar = ArticleBar::new(bar_rect, ArticleId(42), title, false, switch, &mut e.context);
            let label = bar.children().iter().filter_map(|c| c.downcast_ref::<Label>()).min_by_key(|l| l.rect().min.x).unwrap();
            let mut fb = Pixmap::new(1264, 121, 1);
            label.render(&mut fb, r, &mut e.context.fonts);
            let inked = |x: i32| (r.min.y..r.max.y).any(|y| fb.get_pixel(x as u32, y as u32).gray() < 128);
            let last = (r.min.x..r.max.x).rev().find(|&x| inked(x)).expect("ink");
            assert!(last < r.max.x - em / 4 + 1, "{switch:?}: clear of the buttons");
            // A longer title is cut at a word, with an ellipsis, still clear of the buttons.
            if whole {
                let mut expected = Pixmap::new(1264, 121, 1);
                let font = font_from_style(&mut e.context.fonts, &TITLE_STYLE, dpi);
                let baseline = r.max.y - (r.height() as i32 - font.x_heights.1 as i32) / 2;
                let plan = font.plan(&fits, None, None);
                font.render(&mut expected, plato_core::color::BLACK, &plan, Point::new(r.min.x, baseline));
                assert!(fb.data == expected.data, "{switch:?}: the whole title shows in bold");
            }
        }
    }
}

#[test]
fn article_bar_layout_and_actions_with_or_without_comments() {
    use plato_core::view::{icon::Icon, label::Label};

    let mut e = env();
    let pad = (16.0 * f32::from(plato_core::device::CURRENT_DEVICE.dpi) / 300.0).round() as i32;
    for width in [1264, 1680, 758] {
        let bar_rect = Rectangle::new(Point::new(17, 10), Point::new(17 + width, 131));
        for switch in [None, Some((DocKind::Article, None)), Some((DocKind::Article, Some(42))), Some((DocKind::Comments, Some(42)))] {
            let mut bar = ArticleBar::new(bar_rect, ArticleId(42), "Title".into(), false, switch, &mut e.context);
            let mut labels = bar.children().iter().filter_map(|c| c.downcast_ref::<Label>()).collect::<Vec<_>>();
            labels.sort_by_key(|c| c.rect().min.x);
            let [title, aa] = labels.as_slice() else { panic!("title and Aa") };
            assert_eq!(title.rect().min.x, bar_rect.min.x + pad);
            let comments_action = if let Some((current, _)) = switch {
                let button = bar.child(locate::<CommentsButton>(&bar).expect("comments button"));
                assert_eq!(title.rect().max.x, button.rect().min.x);
                assert_eq!(button.rect().max.x, aa.rect().min.x);
                let other = if current == DocKind::Article { DocKind::Comments } else { DocKind::Article };
                Some((button.rect().center(), other))
            } else {
                assert_eq!(title.rect().max.x, aa.rect().min.x);
                assert!(locate::<CommentsButton>(&bar).is_none());
                None
            };
            let icons = bar.children().iter().filter_map(|c| c.downcast_ref::<Icon>()).collect::<Vec<_>>();
            assert_eq!(icons.len(), 3, "no top Back icon");
            let icon = |name| icons.iter().find(|i| i.name == name).expect("action icon");
            let star = icon("bookmark");
            let star_id = star.id();
            let star_rect = *star.rect();
            let aa = aa.rect().center();
            let archive = icon("archive").rect().center();
            let more = *icon("more").rect();
            let mut rendered = Vec::new();
            for starred in [true, false] {
                let mut rq = RenderQueue::new();
                bar.set_starred(starred, &mut rq);
                let star = bar.children().iter().find(|c| c.id() == star_id).unwrap().downcast_ref::<Icon>().unwrap();
                assert_eq!(star.name, if starred { "bookmark-filled" } else { "bookmark" });
                assert_eq!(rq.values().flatten().copied().collect::<Vec<_>>(), [(Some(star_id), star_rect)]);
                let mut fb = Pixmap::new(bar_rect.max.x as u32, bar_rect.max.y as u32, 1);
                star.render(&mut fb, star_rect, &mut e.context.fonts);
                rendered.push(fb.data.into_iter().filter(|&value| value < 128).count());
                rq.clear();
                bar.set_starred(starred, &mut rq);
                assert!(rq.is_empty());
            }
            assert!(rendered[0] > rendered[1] && rendered[1] > 0, "filled and outline bookmark ink");
            let mut tap = |point| {
                let mut bus = VecDeque::new();
                assert!(plato_core::view::handle_event(&mut bar, &Event::Gesture(Gest::Tap(point)), &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context));
                assert_eq!(bus.len(), 1);
                bus.pop_front().unwrap()
            };
            assert!(matches!(tap(aa), Event::Toggle(ViewId::TextPanel)));
            assert!(matches!(tap(star_rect.center()), Event::ArticleAction(ArticleId(42), ArticleAction::ToggleStar)));
            assert!(matches!(tap(archive), Event::ArticleAction(ArticleId(42), ArticleAction::Archive)));
            assert!(matches!(tap(more.center()), Event::ToggleNear(ViewId::ArticleMenu, rect) if rect == more));
            if let Some((point, other)) = comments_action {
                assert!(matches!(tap(point), Event::ShowDocument(ArticleId(42), kind) if kind == other));
            }
        }
    }
}

#[test]
fn headline_tap_opens_ribbon_tap_saves_hold_shows_the_menu() {
    let e = env();
    let item = e.context.inoink.store().unwrap().query_articles(&ArticleQuery { collection: Some(Collection::All), limit: 1, ..Default::default() }).unwrap().items[0].clone();
    let id = item.id;
    let rect = Rectangle::new(Point::new(0, 0), Point::new(1264, 163));
    let mut row = ArticleRow::new(rect, item, 0, RowMode::OpenMenu, false, plato_core::view::inoink::row::RowLook::default());
    let mut e = e;
    let mut run = |g: GestureEvent| {
        let mut bus = VecDeque::new();
        let mut rq = RenderQueue::new();
        row.handle_event(&Event::Gesture(g), &e.tx, &mut bus, &mut rq, &mut e.context);
        bus
    };
    let bus = run(Gest::Tap(Point::new(rect.max.x - 5, 80)));
    assert!(matches!(bus.front(), Some(Event::ArticleAction(i, ArticleAction::ToggleStar)) if *i == id));
    let bus = run(Gest::Tap(Point::new(400, 80)));
    assert!(matches!(bus.front(), Some(Event::OpenArticle(i)) if *i == id));
    let bus = run(Gest::HoldFingerShort(Point::new(400, 80), 0));
    assert!(matches!(bus.front(), Some(Event::ToggleBookMenu(..))));
    // The save zone is 108 px wide at 300 dpi, along the whole row; a hold there still opens the menu.
    let zone = (108.0 * f32::from(plato_core::device::CURRENT_DEVICE.dpi) / 300.0).round() as i32;
    for y in [2, 80, 160] {
        let bus = run(Gest::Tap(Point::new(rect.max.x - zone, y)));
        assert!(matches!(bus.front(), Some(Event::ArticleAction(_, ArticleAction::ToggleStar))), "edge of the zone at {y}");
    }
    let bus = run(Gest::Tap(Point::new(rect.max.x - zone - 1, 80)));
    assert!(matches!(bus.front(), Some(Event::OpenArticle(_))), "just left of it opens");
    let bus = run(Gest::HoldFingerShort(Point::new(rect.max.x - 5, 80), 0));
    assert!(matches!(bus.front(), Some(Event::ToggleBookMenu(..))));
    // In selection mode the whole row ticks.
    let item = e.context.inoink.store().unwrap().query_articles(&ArticleQuery { collection: Some(Collection::All), limit: 1, ..Default::default() }).unwrap().items[0].clone();
    let mut select = ArticleRow::new(rect, item, 0, RowMode::Select, false, plato_core::view::inoink::row::RowLook::default());
    let mut bus = VecDeque::new();
    select.handle_event(&Event::Gesture(Gest::Tap(Point::new(rect.max.x - 5, 80))), &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context);
    assert!(matches!(bus.front(), Some(Event::Select(EntryId::InoInk(InoInkEntry::ToggleSelected(_))))));
}

#[test]
fn the_select_button_enters_and_leaves_selection_mode() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ToggleSelectMode)));
    assert_eq!(home.selected_articles(), Some(vec![]), "nothing ticked");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ToggleSelectMode)));
    assert_eq!(home.selected_articles(), None);
}

#[test]
fn archive_is_silent_and_menu_undo_survives_paging() {
    let mut e = env();
    for i in 10..30u64 {
        e.context.inoink.store_mut().unwrap().upsert_article(&rec(i, (i as i64) * 1_000_000_000, false), 0).unwrap();
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let before = rows(&home).len();
    let children = home.children().len();
    send(&mut home, &mut e, Event::ToggleBookMenu(plato_core::geom::Rectangle::default(), 0));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Article(ArticleAction::Archive))));
    assert!(matches!(e.context.inoink.last_undo, Some(Undo::Archive(_))));
    assert!(locate::<Notification>(&home).is_none());
    assert_eq!(home.children().len(), children);
    assert_eq!(rows(&home).len(), before, "full row capacity remains");
    let last_on_first = *rows(&home).last().unwrap();
    send(&mut home, &mut e, Event::Page(CycleDir::Next));
    assert!(has_undo(&e));
    assert_eq!(rows(&home)[0], last_on_first - 1, "the next page starts after the last headline shown");
    send(&mut home, &mut e, Event::Reseed);
    assert!(has_undo(&e));
    assert!(locate::<Notification>(&home).is_none());
}

#[test]
fn menu_undo_restores_silently_and_disappears() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert!(!has_undo(&e));
    send(&mut home, &mut e, Event::ToggleBookMenu(plato_core::geom::Rectangle::default(), 0));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Article(ArticleAction::Archive))));
    assert!(has_undo(&e));
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(4), &Membership::Archived).unwrap());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UndoDone)));
    assert!(locate::<Notification>(&home).is_none());
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(4), &Membership::Archived).unwrap());
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    assert!(e.context.inoink.last_undo.is_none());
    assert!(!has_undo(&e));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UndoDone)));
    assert!(locate::<Notification>(&home).is_none());
    assert!(!has_undo(&e));
}

#[test]
fn latest_successful_action_replaces_menu_undo() {
    let mut e = env();
    let outcome = apply_article_action(&mut e.context, ArticleId(4), &ArticleAction::Archive).unwrap();
    assert!(outcome.message.is_none());
    let first = e.context.inoink.last_undo;
    assert!(matches!(first, Some(Undo::Archive(_))));
    let store = e.context.inoink.store.take();
    assert_eq!(apply_bulk_action(&mut e.context, &[ArticleId(3)], BulkAction::MarkRead).unwrap_err(), SAVE_FAILED);
    assert_eq!(e.context.inoink.last_undo, first);
    assert_eq!(undo_done(&mut e.context).unwrap_err(), SAVE_FAILED);
    assert_eq!(e.context.inoink.last_undo, first);
    e.context.inoink.store = store;
    assert_eq!(apply_bulk_action(&mut e.context, &[ArticleId(3)], BulkAction::MarkRead).unwrap(), 1);
    assert!(matches!(e.context.inoink.last_undo, Some(Undo::Bulk(_))));
    assert!(has_undo(&e));
    assert!(undo_done(&mut e.context).unwrap().message.is_none());
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(4), &Membership::Archived).unwrap());
    assert!(!st.effective(ArticleId(3), &Membership::Read).unwrap());
    assert!(e.context.inoink.last_undo.is_none());
    assert!(!has_undo(&e));
}


fn wait_grace() {
    std::thread::sleep(CONTINUE_GRACE + std::time::Duration::from_millis(50));
}

fn tap_rect(r: Rectangle) -> Event {
    Event::Gesture(GestureEvent::Tap(Point::new((r.min.x + r.max.x) / 2, (r.min.y + r.max.y) / 2)))
}

fn show_end(e: &mut Env, ids: &[u64], read_later: bool, id: u64) -> Reader {
    let mut reader = open(e, ids, read_later, id);
    drive(&mut reader, e, swipe_h(1000, 200));
    sent(e);
    reader
}

fn flags(e: &Env, id: u64) -> (bool, bool) {
    let st = e.context.inoink.store().unwrap();
    (st.effective(ArticleId(id), &Membership::Read).unwrap(), st.effective(ArticleId(id), &Membership::Starred).unwrap())
}

#[test]
fn end_popup_offers_states_defaulting_to_mark_read() {
    let mut e = env();
    let reader = show_end(&mut e, &[2, 1], true, 2);
    assert_eq!(end_popup(&reader).choices(), vec![EndState::MarkRead, EndState::Archive, EndState::Leave]);
    assert_eq!(end_popup(&reader).state(), EndState::MarkRead);
    assert!(end_popup(&reader).next_title().is_some());
}

#[test]
fn end_popup_hides_archive_when_not_starred() {
    let mut e = env();
    let reader = show_end(&mut e, &[4, 3], false, 4);
    assert_eq!(end_popup(&reader).choices(), vec![EndState::MarkRead, EndState::Leave]);
}

#[test]
fn a_read_article_defaults_to_leaving_it() {
    let mut e = env();
    apply_article_action(&mut e.context, ArticleId(4), &ArticleAction::MarkRead).unwrap();
    let reader = show_end(&mut e, &[4, 3], false, 4);
    assert_eq!(end_popup(&reader).state(), EndState::Leave);
    assert_eq!(end_popup(&reader).choices(), vec![EndState::Leave]);
}

#[test]
fn archive_is_remembered_for_saved_articles() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[2, 1], true, 2);
    let r = end_popup(&reader).toggle_rects()[1];
    drive(&mut reader, &mut e, tap_rect(r));
    let back = end_popup(&reader).back_rect();
    drive(&mut reader, &mut e, tap_rect(back));
    assert!(e.context.inoink.end_archive());
    let reader = show_end(&mut e, &[2, 1], true, 1);
    assert_eq!(end_popup(&reader).state(), EndState::Archive);
}

#[test]
fn choosing_mark_read_forgets_archive() {
    let mut e = env();
    e.context.inoink.set_end_archive(true);
    let mut reader = show_end(&mut e, &[2, 1], true, 2);
    let r = end_popup(&reader).toggle_rects()[0];
    drive(&mut reader, &mut e, tap_rect(r));
    let back = end_popup(&reader).back_rect();
    drive(&mut reader, &mut e, tap_rect(back));
    assert!(!e.context.inoink.end_archive());
    let reader = show_end(&mut e, &[2, 1], true, 1);
    assert_eq!(end_popup(&reader).state(), EndState::MarkRead);
}

#[test]
fn remembered_archive_does_not_apply_to_unsaved_articles() {
    let mut e = env();
    e.context.inoink.set_end_archive(true);
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    assert_eq!(end_popup(&reader).state(), EndState::MarkRead);
    let back = end_popup(&reader).back_rect();
    drive(&mut reader, &mut e, tap_rect(back));
    assert!(e.context.inoink.end_archive(), "an unsaved article's choice leaves the memory alone");
}

#[test]
fn closing_the_popup_keeps_the_memory() {
    let mut e = env();
    e.context.inoink.set_end_archive(true);
    let mut reader = show_end(&mut e, &[2, 1], true, 2);
    drive(&mut reader, &mut e, swipe_h(200, 1000));
    assert!(locate_by_id(&reader, ViewId::ArticleEnd).is_none());
    assert!(e.context.inoink.end_archive());
}

#[test]
fn paging_past_the_end_records_local_finish() {
    let mut e = env();
    let _reader = show_end(&mut e, &[2, 1], true, 2);
    assert_eq!(e.context.inoink.store().unwrap().local_progress(ArticleId(2)).unwrap(), Some(100));
}

fn with_web_progress(e: &mut Env, id: u64, percent: u8) {
    let r = ArticleRecord {
        saved_progress: Some(inoink::model::SavedProgress { kind: inoink::model::SavedKind::Article, length_secs: None, percent, finished: false }),
        ..rec(id, id as i64 * 100 * 1_000_000, true)
    };
    e.context.inoink.store_mut().unwrap().upsert_article(&r, 0).unwrap();
}

#[test]
fn an_article_started_on_the_web_opens_near_that_place() {
    let mut e = env();
    with_web_progress(&mut e, 2, 50);
    let OpenResult::Ready(a) = open_article(&mut e.context, ArticleId(2)) else { panic!("cached") };
    let len = std::fs::metadata(&a.path).unwrap().len() as usize;
    assert_eq!(a.offset, Some(len / 2));
    with_web_progress(&mut e, 1, 100);
    let OpenResult::Ready(a) = open_article(&mut e.context, ArticleId(1)) else { panic!("cached") };
    assert_eq!(a.offset, None, "a finished article opens at the top");
}

#[test]
fn a_local_position_wins_over_web_progress() {
    let mut e = env();
    with_web_progress(&mut e, 2, 50);
    let hash = e.context.inoink.store().unwrap().latest_version(ArticleId(2)).unwrap().unwrap().hash;
    let pos = ReadingPosition { content_hash: hash, offset: 5, anchor: String::new(), font_size: None };
    e.context.inoink.store_mut().unwrap().save_position(ArticleId(2), &pos).unwrap();
    let OpenResult::Ready(a) = open_article(&mut e.context, ArticleId(2)) else { panic!("cached") };
    assert_eq!(a.offset, Some(5));
}

#[test]
fn read_later_filters_by_progress() {
    let mut e = env();
    with_web_progress(&mut e, 2, 30);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(plato_core::view::inoink::state::Tab::Saved))));
    assert_eq!(rows(&home), vec![2, 1], "newest saved first by default");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ProgressFilter(inoink::model::ProgressFilter::InProgress))));
    assert_eq!(e.context.inoink.view_options().progress, inoink::model::ProgressFilter::InProgress);
    assert_eq!(rows(&home), vec![2]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ProgressFilter(inoink::model::ProgressFilter::All))));
    assert_eq!(rows(&home), vec![2, 1], "tapping the active chip again turns it off");
}

fn chip_labels(home: &InoInkHome) -> Option<Vec<String>> {
    home.children()[4].children().iter().find_map(|c| c.downcast_ref::<plato_core::view::inoink::chips::ChipRow>()).map(|c| c.labels())
}

#[test]
fn read_later_shows_chips_with_counts() {
    let mut e = env();
    with_web_progress(&mut e, 2, 30);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(chip_labels(&home), None, "not in the Newsfeed");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    let want = ["All 2", "In progress 1", "Finished 0", "Articles 2", "Videos 0", "Podcasts 0"];
    assert_eq!(chip_labels(&home).unwrap(), want);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::KindFilter(KindFilter::Podcasts))));
    assert_eq!(rows(&home), Vec::<u64>::new());
    assert_eq!(chip_labels(&home).unwrap()[..3], ["All 0", "In progress 0", "Finished 0"]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::KindFilter(KindFilter::All))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Archived))));
    assert_eq!(chip_labels(&home).unwrap(), ["All 0", "Finished 0", "Unfinished 0"]);
}

#[test]
fn chips_cost_one_unit() {
    let mut e = env();
    {
        let store = e.context.inoink.store_mut().unwrap();
        for id in 10..30u64 {
            store.upsert_article(&rec(id, id as i64 * 1_000_000, true), 0).unwrap();
        }
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let n = rows(&home).len();
    assert!(n > 3);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert_eq!(rows(&home).len(), n - 1);
}

#[test]
fn selection_footer_offers_archive_in_read_later_and_restore_in_archive() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::Page))));
    // Prev, next, then Archive first.
    let archive = *home.children()[6].children()[2].rect();
    tap_home(&mut home, &mut e, archive);
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(1), &Membership::Archived).unwrap() && st.effective(ArticleId(2), &Membership::Archived).unwrap());
    assert!(!st.effective(ArticleId(1), &Membership::Starred).unwrap());
    assert!(has_undo(&e));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Archived))));
    assert_eq!(rows(&home), vec![2, 1]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::Page))));
    let restore = *home.children()[6].children()[2].rect();
    tap_home(&mut home, &mut e, restore);
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(1), &Membership::Starred).unwrap() && !st.effective(ArticleId(1), &Membership::Archived).unwrap());
}

#[test]
fn archive_all_asks_then_moves_everything_and_undoes() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkRead(ListSpan::All))));
    assert!(locate_by_id(&home, ViewId::ConfirmDialog).is_some(), "asks first");
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Starred).unwrap());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmArchiveAll)));
    assert_eq!(rows(&home), Vec::<u64>::new(), "Read later is empty");
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(2), &Membership::Archived).unwrap());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UndoDone)));
    assert_eq!(rows(&home), vec![2, 1]);
}

#[test]
fn archive_all_follows_the_chips_and_not_a_selection() {
    let mut e = env();
    with_web_progress(&mut e, 2, 30);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    // While selecting, the button is Mark read again: no Archive all prompt.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::Page))));
    assert_eq!(chip_labels(&home), None, "no chips while selecting");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkRead(ListSpan::All))));
    assert!(locate_by_id(&home, ViewId::ConfirmDialog).is_none());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::CancelSelection)));
    // With In progress chosen, only the article in progress is archived.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ProgressFilter(ProgressFilter::InProgress))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::MarkRead(ListSpan::All))));
    assert!(locate_by_id(&home, ViewId::ConfirmDialog).is_some());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmArchiveAll)));
    let st = e.context.inoink.store().unwrap();
    assert!(st.effective(ArticleId(2), &Membership::Archived).unwrap());
    assert!(st.effective(ArticleId(1), &Membership::Starred).unwrap(), "not in progress: stays");
}

#[test]
fn swiping_on_marks_read_and_opens_the_next() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[2, 1], true, 2);
    wait_grace();
    drive(&mut reader, &mut e, swipe_h(1000, 200));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(1)]);
    assert_eq!(flags(&e, 2), (true, true), "read, still saved");
}

#[test]
fn archive_then_swipe_up_archives_and_opens_the_next() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[2, 1], true, 2);
    let r = end_popup(&reader).toggle_rects()[1];
    drive(&mut reader, &mut e, tap_rect(r));
    assert_eq!(end_popup(&reader).state(), EndState::Archive);
    wait_grace();
    drive(&mut reader, &mut e, swipe_v(1400, 600));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(1)]);
    assert_eq!(flags(&e, 2), (false, false), "unread, out of Read later");
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(2), &Membership::Archived).unwrap());
    assert!(e.context.inoink.last_undo.is_some(), "undoable");
}

#[test]
fn keep_unread_and_back_to_list() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    let keep = end_popup(&reader).toggle_rects()[1];
    drive(&mut reader, &mut e, tap_rect(keep));
    let back = end_popup(&reader).back_rect();
    drive(&mut reader, &mut e, tap_rect(back));
    let evts = sent(&e);
    assert!(opens(&evts).is_empty());
    assert!(evts.iter().any(|ev| matches!(ev, Event::Back)));
    assert!(!flags(&e, 4).0, "left unread");
}

#[test]
fn back_to_list_marks_read_by_default() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    let back = end_popup(&reader).back_rect();
    drive(&mut reader, &mut e, tap_rect(back));
    assert!(sent(&e).iter().any(|ev| matches!(ev, Event::Back)));
    assert!(flags(&e, 4).0);
}

#[test]
fn a_swipe_right_after_the_popup_opens_is_ignored() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_h(1000, 200));
    assert!(opens(&sent(&e)).is_empty());
    assert!(locate_by_id(&reader, ViewId::ArticleEnd).is_some());
    assert!(!flags(&e, 4).0);
}

#[test]
fn swiping_back_closes_the_end_popup() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    drive(&mut reader, &mut e, swipe_h(200, 1000));
    assert!(locate_by_id(&reader, ViewId::ArticleEnd).is_none());
    assert!(opens(&sent(&e)).is_empty());
    assert!(!flags(&e, 4).0);
}

#[test]
fn forward_in_the_end_popup_continues_with_the_state() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    wait_grace();
    drive(&mut reader, &mut e, press(ButtonCode::Forward, ButtonStatus::Pressed));
    drive(&mut reader, &mut e, press(ButtonCode::Forward, ButtonStatus::Released));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
    assert!(flags(&e, 4).0);
}

#[test]
fn continuing_from_the_last_article_returns_to_the_list() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4], false, 4);
    assert!(end_popup(&reader).next_title().is_none());
    wait_grace();
    drive(&mut reader, &mut e, swipe_h(1000, 200));
    assert!(sent(&e).iter().any(|ev| matches!(ev, Event::Back)));
}

fn footer_chevrons(reader: &Reader, e: &mut Env) -> [(Rectangle, u8); 2] {
    use plato_core::device::CURRENT_DEVICE;
    use plato_core::view::inoink::navigation_footer::{footer_rect, FooterSlots};

    let row = footer_rect(*reader.rect(), CURRENT_DEVICE.dpi);
    let slots = FooterSlots::new(row, true);
    let footer = reader.child(locate_by_id(reader, ViewId::ArticleFooter).expect("footer"));
    let mut fb = Pixmap::new(reader.rect().width(), reader.rect().height(), 1);
    footer.render(&mut fb, *footer.rect(), &mut e.context.fonts);
    [slots.previous.unwrap(), slots.next.unwrap()].map(|cell| {
        let fb = &fb;
        let darkest = (cell.min.y..cell.max.y).flat_map(|y|
            (cell.min.x..cell.max.x).map(move |x| fb.get_pixel(x as u32, y as u32).gray()))
            .min().unwrap();
        (cell, darkest)
    })
}

#[test]
fn the_footer_chevrons_are_black_and_open_the_neighbours() {
    use plato_core::color::BLACK;

    let mut e = env();
    let mut reader = open(&mut e, &[4, 3, 2], false, 3);
    let middle = reader.rect().center();
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(middle)));
    let [(previous, previous_ink), (next, next_ink)] = footer_chevrons(&reader, &mut e);
    assert_eq!([previous_ink, next_ink], [BLACK.gray(); 2]);
    sent(&e);
    drive(&mut reader, &mut e, tap_rect(next));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(2)]);
    // A second request while the first opens is ignored, so the other side gets a fresh reader.
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3, 2], false, 3);
    let middle = reader.rect().center();
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(middle)));
    sent(&e);
    drive(&mut reader, &mut e, tap_rect(previous));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(4)]);
}

#[test]
fn the_footer_chevrons_are_gray_and_inert_without_neighbours() {
    use plato_core::color::GRAY07;

    let mut e = env();
    let mut reader = open(&mut e, &[4], false, 4);
    let middle = reader.rect().center();
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(middle)));
    let chevrons = footer_chevrons(&reader, &mut e);
    let location = reader.location();
    sent(&e);
    for (cell, ink) in chevrons {
        assert_eq!(ink, GRAY07.gray(), "disabled chevron is visible in grey");
        drive(&mut reader, &mut e, tap_rect(cell));
    }
    assert!(sent(&e).is_empty());
    assert_eq!(reader.location(), location);
}

#[test]
fn the_next_article_button_continues_with_the_state() {
    let mut e = env();
    let mut reader = show_end(&mut e, &[4, 3], false, 4);
    let next = end_popup(&reader).continue_rect().expect("a Next article button");
    let back = end_popup(&reader).back_rect();
    assert_eq!(next.min.y, back.min.y, "side by side");
    assert!(back.max.x <= next.min.x, "Back to list on the left");
    drive(&mut reader, &mut e, tap_rect(next));
    assert_eq!(opens(&sent(&e)), vec![ArticleId(3)]);
    assert!(flags(&e, 4).0);
}

#[test]
fn the_last_article_has_no_next_button() {
    let mut e = env();
    let reader = show_end(&mut e, &[4], false, 4);
    assert!(end_popup(&reader).continue_rect().is_none());
}

/// The radio buttons of Main menu > Settings > Automatic sync Wi-Fi: (label, selected).
fn wifi_policy_radios(e: &Env) -> Vec<(String, bool)> {
    let menu = plato_core::view::inoink::manage::main_menu_entries(&e.context);
    let settings = menu.into_iter().find_map(|k| match k {
        EntryKind::SubMenu(l, v) if l == "Settings" => Some(v),
        _ => None,
    }).expect("Settings");
    let wifi = settings.into_iter().find_map(|k| match k {
        EntryKind::SubMenu(l, v) if l == "Automatic sync Wi-Fi" => Some(v),
        _ => None,
    }).expect("Automatic sync Wi-Fi");
    wifi.into_iter().filter_map(|k| match k {
        EntryKind::RadioButton(l, _, on) => Some((l, on)),
        _ => None,
    }).collect()
}

#[test]
fn wifi_policy_defaults_to_wait_and_is_saved() {
    use inoink::runtime::{SyncStatus, WifiPolicy};
    let mut e = env();
    assert_eq!(e.context.settings.inoink.wifi_policy, WifiPolicy::Wait);
    assert_eq!(wifi_policy_radios(&e), vec![("Wait for Wi-Fi".to_string(), true), ("Turn on Wi-Fi to sync".to_string(), false)]);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::SetWifiPolicy(WifiPolicy::TurnOn))));
    assert_eq!(e.context.settings.inoink.wifi_policy, WifiPolicy::TurnOn);
    assert_eq!(e.context.inoink.settings.wifi_policy, WifiPolicy::TurnOn);
    assert_eq!(wifi_policy_radios(&e), vec![("Wait for Wi-Fi".to_string(), false), ("Turn on Wi-Fi to sync".to_string(), true)]);

    // Saved in Settings.toml; a file from before the setting existed reads as Wait.
    let path = e.context.inoink.data_dir.join("Settings-test.toml");
    plato_core::helpers::save_toml(&e.context.settings, &path).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains("wifi-policy = \"turn-on\""));
    let back: Settings = plato_core::helpers::load_toml(&path).unwrap();
    assert_eq!(back.inoink.wifi_policy, WifiPolicy::TurnOn);
    let old = std::fs::read_to_string(&path).unwrap().replace("wifi-policy = \"turn-on\"\n", "");
    std::fs::write(&path, old).unwrap();
    let back: Settings = plato_core::helpers::load_toml(&path).unwrap();
    assert_eq!(back.inoink.wifi_policy, WifiPolicy::Wait);

    e.context.inoink.status = SyncStatus::Connecting;
    assert_eq!(e.context.inoink.status_text(), "Turning on Wi-Fi");
    e.context.inoink.status = SyncStatus::Stopped;
    assert_eq!(e.context.inoink.status_text(), "Sync stopped after 3 failures: tap sync to retry");
}

fn set_tags(e: &mut Env, tags: &[(&str, &str)]) {
    let list: Vec<inoink::store::TagInfo> =
        tags.iter().map(|(n, k)| inoink::store::TagInfo { id: format!("user/-/label/{n}"), kind: (*k).into(), sort_id: "00000001".into() }).collect();
    e.context.inoink.store_mut().unwrap().replace_tags(&list).unwrap();
}

#[test]
fn tabs_mirror_inoreader() {
    use plato_core::view::inoink::tab_bar::TABS;
    assert_eq!(TABS, [Tab::Newsfeed, Tab::Browse, Tab::Saved]);
}

#[test]
fn saved_picker_lists_read_later_archive_and_tags() {
    let mut e = env();
    set_tags(&mut e, &[("savelog", "tag"), ("Tech", "folder")]);
    e.context.inoink.set_tab(Tab::Saved);
    e.context.inoink.toggle_picker();
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(home.category_labels(), vec!["Read later", "Archive", "Web pages", "Annotations", "Tags", "savelog"]);
}

#[test]
fn browse_lists_folders_then_monitoring_feeds() {
    let mut e = env();
    set_tags(&mut e, &[("Tech", "folder"), ("rust", "active_search")]);
    e.context.inoink.set_tab(Tab::Browse);
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(home.category_labels(), vec!["Tech", "Monitoring feeds", "rust"]);
    assert_eq!(chip_labels(&home), Some(vec!["Folders".to_string(), "Feeds".to_string()]));
}

fn subscribe(e: &mut Env, feeds: &[(&str, &str, &[&str])]) {
    let subs: Vec<inoink::store::Subscription> = feeds
        .iter()
        .map(|(id, title, folders)| inoink::store::Subscription {
            id: id.to_string(),
            title: title.to_string(),
            url: String::new(),
            html_url: String::new(),
            sort_id: String::new(),
            first_item_usec: 0,
            folders: folders.iter().map(|f| f.to_string()).collect(),
        })
        .collect();
    e.context.inoink.store_mut().unwrap().replace_subscriptions(&subs).unwrap();
}

#[test]
fn feeds_directory_lists_sorts_and_filters_every_subscription() {
    use plato_core::view::inoink::state::Directory;
    let mut e = env();
    // x has the four fixture articles; b and c none; c is in two folders and listed once.
    subscribe(&mut e, &[("feed/https://x.example/rss", "Xylophone", &[]), ("feed/b", "beta", &["Tech"]), ("feed/c", "Alpha", &["Tech", "News"])]);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Browse))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Directory(Directory::Feeds))));
    assert_eq!(home.category_labels(), vec!["Alpha", "beta", "Xylophone"], "A-Z by default");
    assert_eq!(chip_labels(&home), Some(vec!["Folders".to_string(), "Feeds".to_string()]));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::CategorySort(CategorySort::MostUnread))));
    assert_eq!(home.category_labels(), vec!["Xylophone", "Alpha", "beta"], "ties stay A-Z");
    // Each directory keeps its own order.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Directory(Directory::Folders))));
    assert_eq!(e.context.inoink.category_sort(), CategorySort::Inoreader);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Directory(Directory::Feeds))));
    assert_eq!(e.context.inoink.category_sort(), CategorySort::MostUnread);
    // Search narrows the feeds by name; Back clears it before leaving.
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_some());
    send(&mut home, &mut e, Event::Submit(ViewId::PromptInput, "  ALP ".into()));
    assert_eq!(home.category_labels(), vec!["Alpha"]);
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert_eq!(home.category_labels().len(), 3, "Back clears the search");
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    send(&mut home, &mut e, Event::Submit(ViewId::PromptInput, "zzz".into()));
    assert!(home.category_labels().is_empty());
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert_eq!(home.category_labels().len(), 3);
    assert!(e.context.inoink.show_categories);
    // A feed opens its own list.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Feed(StreamId::new("feed/https://x.example/rss"))))));
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
}

#[test]
fn feeds_directory_is_empty_before_the_first_sync() {
    use plato_core::view::inoink::state::Directory;
    let mut e = env();
    e.context.inoink.set_directory(Directory::Feeds);
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert!(home.category_labels().is_empty());
    assert_eq!(chip_labels(&home), Some(vec!["Folders".to_string(), "Feeds".to_string()]), "the switch stays");
}

#[test]
fn back_returns_to_the_same_directory_page() {
    use plato_core::view::inoink::state::Directory;
    let mut e = env();
    let many: Vec<(String, String)> = (0..40).map(|i| (format!("feed/f{i:02}"), format!("Feed {i:02}"))).collect();
    let feeds: Vec<(&str, &str, &[&str])> = many.iter().map(|(id, t)| (id.as_str(), t.as_str(), &[][..])).collect();
    subscribe(&mut e, &feeds);
    e.context.inoink.set_directory(Directory::Feeds);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let (_, pages, _) = home.page_status();
    assert!(pages > 2, "{pages}");
    send(&mut home, &mut e, Event::Page(CycleDir::Next));
    let first = home.category_labels()[0].clone();
    assert_eq!(home.page_status().0, 2);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Feed(StreamId::new("feed/f20"))))));
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert_eq!(home.page_status().0, 2);
    assert_eq!(home.category_labels()[0], first);
}

#[test]
fn a_held_headline_goes_to_its_feed() {
    let mut e = env();
    let mut r = rec(7, 700_000_000, false);
    r.origin_stream = "user/-/label/Saved".into();
    e.context.inoink.store_mut().unwrap().upsert_article(&r, 0).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let cmds = menu_commands(&home, &e, 3);
    let at = cmds.iter().position(|c| c == "Go to feed").expect("Go to feed");
    assert_eq!(cmds[at + 1], "Details");
    assert!(!menu_commands(&home, &e, 7).contains(&"Go to feed".to_string()), "no feed, no shortcut");
    let item = e.context.inoink.store().unwrap().query_articles(&ArticleQuery { collection: Some(Collection::All), limit: 10, ..Default::default() }).unwrap().items.into_iter().find(|i| i.id.0 == 3).unwrap();
    let go = home.row_menu_entries(&item, &e.context).into_iter().find_map(|k| match k {
        EntryKind::Command(l, EntryId::InoInk(entry)) if l == "Go to feed" => Some(entry),
        _ => None,
    });
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(go.unwrap())));
    assert_eq!(e.context.inoink.tab, Tab::Browse);
    assert_eq!(e.context.inoink.collection, Collection::Feed(StreamId::new("feed/https://x.example/rss")));
    assert!(!e.context.inoink.store().unwrap().effective(ArticleId(3), &Membership::Read).unwrap(), "going there reads nothing");
}

#[test]
fn opening_a_tag_switches_to_saved_and_back_shows_its_list() {
    let mut e = env();
    set_tags(&mut e, &[("savelog", "tag")]);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Tag("savelog".into())))));
    assert_eq!(e.context.inoink.tab, Tab::Saved);
    assert!(!e.context.inoink.show_categories);
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(e.context.inoink.show_categories);
    assert_eq!(home.category_labels(), vec!["Read later", "Archive", "Web pages", "Annotations", "Tags", "savelog"]);
}

#[test]
fn archive_view_lists_archived_articles_and_read_later_drops_them() {
    let mut e = env();
    apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Archived))));
    assert_eq!(e.context.inoink.tab, Tab::Saved);
    assert_eq!(e.context.inoink.collection, Collection::Archived);
    assert_eq!(rows(&home), vec![1]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Newsfeed))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert_eq!(rows(&home), vec![2]);
}

#[test]
fn tapping_the_active_tab_toggles_only_saveds_picker() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let tap = |home: &mut InoInkHome, e: &mut Env, t: Tab| send(home, e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(t))));
    // The Newsfeed has no picker.
    tap(&mut home, &mut e, Tab::Newsfeed);
    assert!(!e.context.inoink.show_categories);
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    // Browse opens on its directory and stays there.
    tap(&mut home, &mut e, Tab::Browse);
    assert!(e.context.inoink.show_categories);
    tap(&mut home, &mut e, Tab::Browse);
    assert!(e.context.inoink.show_categories);
    // From a list, Browse goes back to the directory.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    assert!(!e.context.inoink.show_categories);
    tap(&mut home, &mut e, Tab::Browse);
    assert!(e.context.inoink.show_categories);
    // Saved toggles its picker.
    tap(&mut home, &mut e, Tab::Saved);
    assert!(!e.context.inoink.show_categories);
    tap(&mut home, &mut e, Tab::Saved);
    assert!(e.context.inoink.show_categories);
    tap(&mut home, &mut e, Tab::Saved);
    assert!(!e.context.inoink.show_categories);
}

#[test]
fn the_three_tabs_answer_their_own_cells() {
    use plato_core::view::inoink::tab_bar::TabBar;
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let bar = *home.children()[2].rect();
    assert!(home.children()[2].downcast_ref::<TabBar>().is_some());
    let w = bar.width() as i32;
    for (i, t) in [(1, Tab::Browse), (2, Tab::Saved), (0, Tab::Newsfeed)] {
        let x = bar.min.x + w * (2 * i + 1) / 6;
        let mut bus = VecDeque::new();
        plato_core::view::handle_event(&mut home, &Event::Gesture(GestureEvent::Tap(Point::new(x, bar.center().y))), &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context);
        assert_eq!(e.context.inoink.tab, t, "cell {i}");
    }
}

#[test]
fn tapping_the_other_tab_opens_its_default_view() {
    let mut e = env();
    e.context.inoink.open_collection(Collection::Archived);
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Newsfeed))));
    assert_eq!(e.context.inoink.collection, Collection::All);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert_eq!(e.context.inoink.collection, Collection::Starred);
    assert!(!e.context.inoink.show_categories);
}

#[test]
fn active_tab_names_the_view() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    assert_eq!(home.tab_labels(), vec!["Newsfeed (4)", "Browse", "Read later (2)"]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Archived))));
    assert_eq!(home.tab_labels(), vec!["Newsfeed (4)", "Browse", "Archive \u{25be}"]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Tag("A very long tag name indeed".into())))));
    assert_eq!(home.tab_labels()[2], "A very long tag n\u{2026} \u{25be}");
    // The picker names the section, so its first row is the only "Read later".
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Saved))));
    assert!(e.context.inoink.show_categories);
    assert_eq!(home.tab_labels(), vec!["Newsfeed (4)", "Browse", "Saved \u{25be}"]);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Tab(Tab::Browse))));
    assert_eq!(home.tab_labels(), vec!["Newsfeed (4)", "Browse", "Read later (2)"]);
    // A source names itself, with its unread count and the way back to the directory.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Feed(StreamId::new("feed/https://x.example/rss"))))));
    assert_eq!(home.tab_labels(), vec!["Newsfeed (4)", "https://x.example\u{2026} (4) \u{25be}", "Read later (2)"]);
}

#[test]
fn back_from_a_source_returns_to_its_directory() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    assert_eq!(e.context.inoink.tab, Tab::Browse);
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(e.context.inoink.show_categories);
    assert_eq!(e.context.inoink.directory, plato_core::view::inoink::state::Directory::Folders);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Feed(StreamId::new("feed/https://x.example/rss"))))));
    assert_eq!(rows(&home), vec![4, 3, 2, 1], "a feed's list keeps the usual filters");
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(e.context.inoink.show_categories);
    assert_eq!(e.context.inoink.directory, plato_core::view::inoink::state::Directory::Feeds);
}

fn menu_commands(home: &InoInkHome, e: &Env, id: u64) -> Vec<String> {
    let q = ArticleQuery { collection: None, limit: 10, visit_start_usec: 1, ..Default::default() };
    let item = e.context.inoink.store().unwrap().query_articles(&q).unwrap().items.into_iter().find(|i| i.id.0 == id).unwrap();
    home.row_menu_entries(&item, &e.context).into_iter().filter_map(|k| if let EntryKind::Command(l, _) = k { Some(l) } else { None }).collect()
}

#[test]
fn archived_row_menu_offers_restore_and_remove() {
    let mut e = env();
    apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    let mut rq = RenderQueue::new();
    let home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let cmds = menu_commands(&home, &e, 1);
    assert!(cmds.contains(&"Restore to Read later".to_string()), "{cmds:?}");
    assert!(cmds.contains(&"Remove from Archive".to_string()), "{cmds:?}");
    assert!(!cmds.contains(&"Archive".to_string()), "{cmds:?}");
    let cmds = menu_commands(&home, &e, 2);
    assert!(cmds.contains(&"Archive".to_string()) && cmds.contains(&"Remove from Read later".to_string()), "{cmds:?}");
}

#[test]
fn remove_from_archive_asks_then_applies_and_undoes() {
    let mut e = env();
    apply_article_action(&mut e.context, ArticleId(1), &ArticleAction::Archive).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::RemoveFromArchive(ArticleId(1)))));
    assert!(locate_by_id(&home, ViewId::ConfirmDialog).is_some(), "asks first");
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Archived).unwrap());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmRemoveFromArchive(ArticleId(1)))));
    let st = e.context.inoink.store().unwrap();
    assert!(!st.effective(ArticleId(1), &Membership::Archived).unwrap() && !st.effective(ArticleId(1), &Membership::Starred).unwrap());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::UndoDone)));
    assert!(e.context.inoink.store().unwrap().effective(ArticleId(1), &Membership::Archived).unwrap());
}

fn tap_home(home: &mut InoInkHome, e: &mut Env, rect: Rectangle) {
    let mut bus = VecDeque::new();
    let mut rq = RenderQueue::new();
    plato_core::view::handle_event(home, &tap_rect(rect), &e.tx, &mut bus, &mut rq, &mut e.context);
    assert!(bus.is_empty(), "Home should handle its children's events");
}

fn home_footer_slots(home: &InoInkHome) -> plato_core::view::inoink::navigation_footer::FooterSlots {
    plato_core::view::inoink::navigation_footer::FooterSlots::new(*home.children()[6].rect(), true)
}

#[test]
fn home_footer_back_is_contextual_and_search_precedes_collection() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let back = home_footer_slots(&home).back;
    tap_home(&mut home, &mut e, back);
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_none(), "root back is blank");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(e.context.inoink.show_categories);
    tap_home(&mut home, &mut e, back);
    assert!(e.context.inoink.show_categories, "picker back is blank");
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    // Open search from root, then search results retain their own contextual Back.
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::All))));
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_some());
    send(&mut home, &mut e, Event::Submit(ViewId::PromptInput, "Article 1".into()));
    assert_eq!(rows(&home), vec![1]);
    tap_home(&mut home, &mut e, back);
    assert_eq!(rows(&home), vec![4, 3, 2, 1]);
    for collection in [Collection::Folder("X".into()), Collection::Archived] {
        send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(collection))));
        let tab = e.context.inoink.tab;
        tap_home(&mut home, &mut e, back);
        assert!(e.context.inoink.show_categories);
        assert_eq!(e.context.inoink.tab, tab);
    }
}

#[test]
fn home_footer_back_respects_prompt_and_menu_precedence() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    let back = home_footer_slots(&home).back;
    let show = *home.children()[6].children()[3].rect();
    tap_home(&mut home, &mut e, show);
    assert!(locate_by_id(&home, ViewId::FilterMenu).is_some());
    let menu = home.children()[locate_by_id(&home, ViewId::FilterMenu).unwrap()].rect();
    assert!(menu.max.y <= home.children()[7].rect().min.y);
    tap_home(&mut home, &mut e, back);
    assert!(locate_by_id(&home, ViewId::FilterMenu).is_none());
    assert!(!e.context.inoink.show_categories, "first tap only dismisses menu");
    tap_home(&mut home, &mut e, back);
    assert!(e.context.inoink.show_categories);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(Collection::Folder("X".into())))));
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Subscribe)));
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_some());
    tap_home(&mut home, &mut e, back);
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_some(), "prompt consumes outside taps");
    assert!(!e.context.inoink.show_categories, "prompt prevents collection navigation");
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(locate_by_id(&home, ViewId::PromptDialog).is_none());
}

#[test]
fn home_footer_paired_arrows_page_in_both_directions() {
    let mut e = env();
    for id in 100u64..140 {
        e.context.inoink.store_mut().unwrap().upsert_article(&rec(id, id as i64 * 1_000_000, false), 0).unwrap();
    }
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let slots = home_footer_slots(&home);
    tap_home(&mut home, &mut e, slots.previous.unwrap());
    assert_eq!(home.page_status().0, 1);
    tap_home(&mut home, &mut e, slots.next.unwrap());
    assert_eq!(home.page_status().0, 2);
    tap_home(&mut home, &mut e, slots.previous.unwrap());
    assert_eq!(home.page_status().0, 1);
}

#[test]
fn home_footer_slots_and_selection_remain_disjoint() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let slots = home_footer_slots(&home);
    let footer = &home.children()[6];
    let cells: Vec<_> = footer.children().iter().map(|c| *c.rect()).collect();
    assert_eq!(cells.len(), 7); // back, two arrows, three menus, count
    for (i, a) in cells.iter().enumerate() {
        for b in &cells[i + 1..] { assert!(!a.overlaps(b)); }
    }
    assert_eq!(cells[0], slots.back);
    assert_eq!(cells[1], slots.previous.unwrap());
    assert_eq!(cells[2], slots.next.unwrap());
    for (index, menu) in [(3, ViewId::FilterMenu), (4, ViewId::GroupMenu), (5, ViewId::SortMenu)] {
        tap_home(&mut home, &mut e, cells[index]);
        assert!(locate_by_id(&home, menu).is_some());
        send(&mut home, &mut e, Event::Close(menu));
    }
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::One(ArticleId(4))))));
    assert!(home.selected_articles().is_some());
    assert_eq!(home.children()[6].children().len(), 7, "five actions and edge arrows");
    send(&mut home, &mut e, Event::Toggle(ViewId::SearchBar));
    assert!(home.selected_articles().is_none(), "top Close leaves selection");
}

#[test]
fn menu_headers_are_set_apart_and_inert() {
    use plato_core::view::menu_entry::MenuEntry;
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let near = Rectangle::new(Point::new(400, 1580), Point::new(700, 1680));
    for id in [ViewId::FilterMenu, ViewId::GroupMenu, ViewId::SortMenu] {
        send(&mut home, &mut e, Event::ToggleNear(id, near));
        let menu = &home.children()[locate_by_id(&home, id).expect("menu")];
        let entries: Vec<(Rectangle, EntryKind)> = menu.children().iter().filter_map(|c| c.downcast_ref::<MenuEntry>()).map(|m| (*m.rect(), m.kind().clone())).collect();
        let (header, _) = entries.iter().find(|(_, k)| matches!(k, EntryKind::Header(_))).expect("a header").clone();
        assert!(!entries.iter().any(|(_, k)| matches!(k, EntryKind::Message(..))), "{id:?}: no plain messages");
        let mut fb = Pixmap::new(1264, 1680, 1);
        for child in menu.children() {
            child.render(&mut fb, *child.rect(), &mut e.context.fonts);
        }
        let x = header.center().x as u32;
        assert_eq!(fb.get_pixel(x, (header.max.y - 2) as u32).gray(), 255, "{id:?}: white heading");
        assert!(fb.get_pixel(x, header.max.y as u32).gray() < 255, "{id:?}: divider below heading");
        for evt in [Event::Gesture(Gest::Tap(header.center())), Event::Gesture(Gest::HoldFingerShort(header.center(), 0))] {
            let mut bus = VecDeque::new();
            plato_core::view::handle_event(&mut home, &evt, &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context);
            assert!(bus.is_empty(), "{id:?}: {bus:?}");
            assert!(locate_by_id(&home, id).is_some(), "{id:?}: the menu stays");
        }
        while e.rx.try_recv().is_ok() {}
        send(&mut home, &mut e, Event::ToggleNear(id, near));
        assert!(locate_by_id(&home, id).is_none());
    }
}

#[test]
fn footer_has_separate_show_group_and_sort_menus() {
    let mut e = env();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    let near = plato_core::geom::Rectangle::new(plato_core::geom::Point::new(400, 1580), plato_core::geom::Point::new(700, 1680));
    send(&mut home, &mut e, Event::ToggleNear(ViewId::GroupMenu, near));
    assert!(locate_by_id(&home, ViewId::GroupMenu).is_some());
    // Opening another footer menu replaces the one showing.
    send(&mut home, &mut e, Event::ToggleNear(ViewId::SortMenu, near));
    assert!(locate_by_id(&home, ViewId::GroupMenu).is_none());
    assert!(locate_by_id(&home, ViewId::SortMenu).is_some());
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ViewSort(ArticleSort::Oldest))));
    assert!(locate_by_id(&home, ViewId::SortMenu).is_none(), "choosing closes the menu");
    assert_eq!(rows(&home), vec![1, 2, 3, 4]);
    send(&mut home, &mut e, Event::ToggleNear(ViewId::FilterMenu, near));
    assert!(locate_by_id(&home, ViewId::FilterMenu).is_some());
}

fn radios(entries: &[EntryKind]) -> Vec<(String, bool)> {
    entries.iter().filter_map(|k| if let EntryKind::RadioButton(l, _, on) = k { Some((l.clone(), *on)) } else { None }).collect()
}

#[test]
fn the_reader_menu_offers_rotation_high_up() {
    use plato_core::view::menu::Menu;
    use plato_core::view::menu_entry::MenuEntry;
    let mut e = env();
    let mut reader = open(&mut e, &[4, 3], false, 4);
    let anchor = Rectangle::new(Point::new(1100, 0), Point::new(1264, 100));
    drive(&mut reader, &mut e, Event::ToggleNear(ViewId::ArticleMenu, anchor));
    let menu = locate_by_id(&reader, ViewId::ArticleMenu).map(|i| reader.children()[i].downcast_ref::<Menu>().unwrap()).expect("menu");
    let kinds: Vec<&EntryKind> = menu.children().iter().filter_map(|c| c.downcast_ref::<MenuEntry>()).map(|m| m.kind()).collect();
    let at = kinds.iter().position(|k| matches!(k, EntryKind::SubMenu(l, _) if l == "Rotation")).expect("Rotation");
    assert_eq!(at, 2, "after Mark read and Tags");
}

#[test]
fn rotation_menu_marks_the_fixed_orientation() {
    use plato_core::device::{Orientation, CURRENT_DEVICE};
    use plato_core::settings::RotationLock;
    use plato_core::view::inoink::manage::rotation_menu;
    let mut e = env();
    let sub = |e: &Env, settings: bool| match rotation_menu(&e.context, settings) {
        EntryKind::SubMenu(l, v) if l == "Rotation" => radios(&v),
        other => panic!("{other:?}"),
    };
    let gyro = CURRENT_DEVICE.has_gyroscope();
    e.context.settings.rotation_lock = Some(RotationLock::Landscape);
    let r = sub(&e, false);
    assert!(r.contains(&("Landscape".into(), true)) && r.contains(&("Portrait".into(), false)), "{r:?}");
    assert!(!r.iter().any(|(l, _)| l == "Ignore"), "the reader offers no Ignore");
    e.context.settings.rotation_lock = None;
    let r = sub(&e, true);
    if gyro {
        assert!(r.contains(&("Auto".into(), true)) && r.iter().any(|(l, _)| l == "Ignore"));
    } else {
        // Without a gyroscope the orientation shown is the checked one.
        let portrait = CURRENT_DEVICE.orientation(e.context.display.rotation) == Orientation::Portrait;
        assert!(r.contains(&("Portrait".into(), portrait)) && r.contains(&("Landscape".into(), !portrait)), "{r:?}");
    }
    assert_eq!(settings_submenu(&e, "Rotation").len(), rotation_menu_len(&e));
}

fn rotation_menu_len(e: &Env) -> usize {
    match plato_core::view::inoink::manage::rotation_menu(&e.context, true) {
        EntryKind::SubMenu(_, v) => v.len(),
        _ => 0,
    }
}

#[test]
fn a_lock_turns_to_its_orientation_from_any_rotation() {
    use plato_core::device::{Orientation, CURRENT_DEVICE};
    use plato_core::settings::RotationLock;
    use plato_core::view::inoink::manage::{locked_rotation, sensor_may_rotate};
    for current in 0..4 {
        for (lock, want) in [(RotationLock::Portrait, Orientation::Portrait), (RotationLock::Landscape, Orientation::Landscape)] {
            let n = locked_rotation(current, Some(lock));
            assert_eq!(CURRENT_DEVICE.orientation(n), want, "{current} {lock:?}");
            if CURRENT_DEVICE.orientation(current) == want {
                assert_eq!(n, current, "already there: unchanged");
            }
            assert_eq!(sensor_may_rotate(current, Some(lock)), CURRENT_DEVICE.orientation(current) == want);
        }
        assert_eq!(locked_rotation(current, None), current, "Auto leaves the display alone");
        assert_eq!(locked_rotation(current, Some(RotationLock::Current)), current);
        assert!(sensor_may_rotate(current, None));
        assert!(!sensor_may_rotate(current, Some(RotationLock::Current)));
    }
}

#[test]
fn a_fixed_lock_round_trips_through_the_settings_file() {
    use plato_core::settings::{RotationLock, Settings};
    let mut s = Settings::default();
    s.rotation_lock = Some(RotationLock::Landscape);
    let text = toml::to_string(&s).unwrap();
    let back: Settings = toml::from_str(&text).unwrap();
    assert_eq!(back.rotation_lock, Some(RotationLock::Landscape));
}

fn settings_submenu(e: &Env, name: &str) -> Vec<EntryKind> {
    let settings = plato_core::view::inoink::manage::main_menu_entries(&e.context)
        .into_iter()
        .find_map(|k| match k {
            EntryKind::SubMenu(l, v) if l == "Settings" => Some(v),
            _ => None,
        })
        .unwrap();
    settings
        .into_iter()
        .find_map(|k| match k {
            EntryKind::SubMenu(l, v) if l == name => Some(v),
            _ => None,
        })
        .unwrap()
}

#[test]
fn accounts_menu_lists_services() {
    let e = env();
    let accounts = settings_submenu(&e, "Accounts");
    let names: Vec<String> = accounts
        .iter()
        .filter_map(|k| match k {
            EntryKind::SubMenu(l, _) => Some(l.clone()),
            EntryKind::Command(l, _) => Some(l.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["Inoreader", "Karakeep", "Set up from a phone..."]);
}

#[test]
fn accounts_changed_reloads_once() {
    use inoink::runtime::Update;
    let mut e = env();
    std::fs::write(e.context.inoink.data_dir.join("share.json"), r#"{"karakeep":{"url":"https://k.example","api_key":"k"}}"#).unwrap();
    let u = Update::AccountsChanged(1, "Karakeep is set up".into());
    assert!(e.context.inoink.apply(&u));
    assert!(e.context.inoink.share.karakeep.is_some());
    assert_eq!(e.context.inoink.notice.take().as_deref(), Some("Karakeep is set up"));
    // The view's own call for the same event only asks for a redraw.
    assert!(e.context.inoink.apply(&u));
    assert!(e.context.inoink.notice.is_none());
    assert!(!e.context.inoink.apply(&Update::AccountsChanged(0, "old".into())));
}

#[test]
fn sign_out_karakeep_removes_it() {
    let mut e = env();
    let dir = e.context.inoink.data_dir.clone();
    inoink::share::set_karakeep(&dir, Some(inoink::share::KarakeepConfig { url: "https://k.example".into(), api_key: "k".into() })).unwrap();
    let mut rq = RenderQueue::new();
    let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut rq, &mut e.context);
    send(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ConfirmSignOut(inoink::accounts::Service::Karakeep))));
    assert!(inoink::share::load_config(&dir).unwrap().karakeep.is_none());
    assert!(e.context.inoink.share.karakeep.is_none());
}

#[test]
fn offline_start_leaves_accounts_waiting() {
    let e = env();
    let dir = &e.context.inoink.data_dir;
    std::fs::create_dir_all(dir.join("provision")).unwrap();
    std::fs::write(dir.join("provision/accounts.json"), r#"{"karakeep":{"url":"https://k","api_key":"k"}}"#).unwrap();
    let again = InoInk::open(&e.context.settings.inoink, e.tx.clone(), false).unwrap();
    assert!(again.share.karakeep.is_none());
    assert!(dir.join("provision/accounts.json").exists());
}

#[test]
fn share_message_confirms_sends() {
    use inoink::sync::{CycleReport, ShareResult};
    let ok = |t: &str| ShareResult { target: "karakeep".into(), title: t.into(), error: None };
    assert_eq!(share_message(&CycleReport::default()), None);
    let mut rep = CycleReport { shares: vec![ok("A")], ..Default::default() };
    assert_eq!(share_message(&rep).as_deref(), Some("Sent to Karakeep"));
    rep.shares.push(ok("B"));
    assert_eq!(share_message(&rep).as_deref(), Some("Sent 2 links to Karakeep"));
    rep.shares.push(ShareResult { error: Some("refused".into()), ..ok("C") });
    assert_eq!(share_message(&rep).as_deref(), Some("Karakeep: refused"));
}
