//! Sleep and power-off screens (Settings > Sleep screen): the setting, the menu, what each
//! choice draws and the numbers on the status card. Run through scripts/container-run.sh
//! (links MuPDF).

use inoink::runtime::{SyncStatus, Update};
use inoink::store::{ArticleRecord, Store};
use plato_core::battery::FakeBattery;
use plato_core::color::{BLACK, WHITE};
use plato_core::context::Context;
use plato_core::font::Fonts;
use plato_core::framebuffer::{Framebuffer, Pixmap};
use plato_core::frontlight::LightLevels;
use plato_core::settings::{IntermKind, Settings, SleepScreen};
use plato_core::view::inoink::actions::InoInkEntry;
use plato_core::view::inoink::manage;
use plato_core::view::inoink::sleep::{self, SleepStatus};
use plato_core::view::inoink::state::InoInk;
use plato_core::view::intermission::Intermission;
use plato_core::view::{EntryId, EntryKind, View};
use plato_core::rect;
use std::path::Path;
use std::sync::mpsc;

const W: u32 = 632;
const H: u32 = 840;

fn rec(id: u64, starred: bool) -> ArticleRecord {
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
        timestamp_usec: id as i64 * 1_000_000_000,
        published: id as i64 * 1000,
        summary_html: format!("<p>Body {id}</p>"),
        raw_json: "{}".into(),
        categories: cats,
        ..Default::default()
    }
}

struct Env {
    dir: tempfile::TempDir,
    context: Context,
}

/// Three articles, one of them in Read later. The data folder is `<tmp>/data`, so the
/// screensaver folder is `<tmp>/screensaver`.
fn env() -> Env {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    {
        let mut store = Store::open(&data.join("inoink.db"), "local").unwrap();
        for (id, starred) in [(1u64, true), (2, false), (3, false)] {
            store.upsert_article(&rec(id, starred), 0).unwrap();
        }
        store.checkpoint().unwrap();
    }
    let mut settings = Settings::default();
    settings.inoink.data_dir = data;
    let (tx, _rx) = mpsc::channel();
    let inoink = InoInk::open(&settings.inoink, tx, false).unwrap();
    let fb = Box::new(Pixmap::new(W, H, 3));
    let context = Context::new(fb, None, inoink, settings, Fonts::load().unwrap(), Box::new(FakeBattery::new()), Box::new(LightLevels::default()), Box::new(0u16));
    Env { dir, context }
}

/// Fills the screen with a mid grey "page", then draws the screen for `kind` over it.
fn draw(e: &mut Env, kind: IntermKind) -> Pixmap {
    let mut fb = Pixmap::new(W, H, 3);
    let rect = fb.rect();
    fb.draw_rectangle(&rect, plato_core::color::GRAY08);
    let interm = Intermission::new(rect, kind, &mut e.context);
    interm.render(&mut fb, rect, &mut e.context.fonts);
    fb
}

fn px(fb: &Pixmap, x: u32, y: u32) -> [u8; 3] {
    fb.get_pixel(x, y).rgb()
}

fn write_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    let data: Vec<u8> = (0..w * h).flat_map(|_| rgba).collect();
    writer.write_image_data(&data).unwrap();
}

#[test]
fn the_status_card_is_the_default_and_the_setting_reads_back() {
    assert_eq!(Settings::default().inoink.sleep_screen, SleepScreen::StatusCard);
    let s: Settings = toml::from_str("[inoink]\nsleep-screen = \"current-page\"\n").unwrap();
    assert_eq!(s.inoink.sleep_screen, SleepScreen::CurrentPage);
    let s: Settings = toml::from_str("[inoink]\ncache-budget-mb = 256\n").unwrap();
    assert_eq!(s.inoink.sleep_screen, SleepScreen::StatusCard, "older settings get the default");
    let out = toml::to_string(&Settings::default()).unwrap();
    assert!(out.contains("sleep-screen = \"status-card\""), "{out}");
}

#[test]
fn settings_offer_every_sleep_screen_and_apply_the_choice() {
    let mut e = env();
    let entries = manage::sleep_screen_entries(&e.context);
    let radios: Vec<(String, bool)> = entries
        .iter()
        .filter_map(|k| match k {
            EntryKind::RadioButton(l, EntryId::InoInk(InoInkEntry::SetSleepScreen(_)), on) => Some((l.clone(), *on)),
            _ => None,
        })
        .collect();
    assert_eq!(
        radios,
        vec![("Status card".into(), true), ("Current page".into(), false), ("Picture over the page".into(), false), ("Logo".into(), false)]
    );
    // No pictures yet: the menu says where they go.
    assert!(entries.iter().any(|k| matches!(k, EntryKind::Message(m, _) if m.contains(".adds/inoink/screensaver"))));

    manage::apply(&mut e.context, &InoInkEntry::SetSleepScreen(SleepScreen::Picture), None).unwrap();
    assert_eq!(e.context.settings.inoink.sleep_screen, SleepScreen::Picture);
    assert_eq!(e.context.inoink.settings.sleep_screen, SleepScreen::Picture);

    std::fs::create_dir_all(e.dir.path().join("screensaver")).unwrap();
    write_png(&e.dir.path().join("screensaver/a.png"), 4, 4, [0, 0, 0, 255]);
    let entries = manage::sleep_screen_entries(&e.context);
    assert!(!entries.iter().any(|k| matches!(k, EntryKind::Message(..))));

    let main = manage::main_menu_entries(&e.context);
    let settings = main.iter().find_map(|k| match k {
        EntryKind::SubMenu(l, sub) if l == "Settings" => Some(sub),
        _ => None,
    }).unwrap();
    assert!(settings.iter().any(|k| matches!(k, EntryKind::SubMenu(l, _) if l == "Sleep screen")));
}

#[test]
fn the_card_counts_unread_and_read_later_and_keeps_the_last_sync() {
    let mut e = env();
    assert_eq!(SleepStatus::gather(&mut e.context).sync, "Offline library");
    // After a restart: the last sync recorded in the database.
    e.context.inoink.store_mut().unwrap().set_meta("last_cycle", "1700000000").unwrap();
    let s = SleepStatus::gather(&mut e.context).sync;
    assert!(s.starts_with("Synced Nov 1"), "{s}");
    e.context.inoink.apply(&Update::Status(SyncStatus::Idle { last_sync: Some(1_800_000_000) }));
    e.context.inoink.apply(&Update::Status(SyncStatus::Offline));
    let s = SleepStatus::gather(&mut e.context);
    assert_eq!((s.unread, s.read_later, s.pending), (3, 1, 0));
    assert!(s.sync.starts_with("Synced "), "{}", s.sync);
    assert_eq!(s.battery, Some((50, plato_core::battery::Status::Discharging)));
    assert_eq!(s.details().last().unwrap(), "Battery 50%");
}

#[test]
fn the_status_card_covers_the_page_and_power_off_is_dark() {
    let mut e = env();
    let fb = draw(&mut e, IntermKind::Suspend);
    assert_eq!(px(&fb, 1, 1), WHITE.rgb(), "plain paper");
    assert!((0..H).any(|y| px(&fb, W / 2, y) == BLACK.rgb()), "the card is drawn");

    // Powering off shows the dark card whatever is chosen for sleep, except Plato's logo.
    for choice in [SleepScreen::StatusCard, SleepScreen::CurrentPage, SleepScreen::Picture] {
        e.context.settings.inoink.sleep_screen = choice;
        let fb = draw(&mut e, IntermKind::PowerOff);
        assert_eq!(px(&fb, 1, 1), BLACK.rgb(), "{choice:?}");
        assert!((0..H).any(|y| px(&fb, W / 2, y) == WHITE.rgb()), "{choice:?}");
    }
}

#[test]
fn the_current_page_stays_with_a_label() {
    let mut e = env();
    e.context.settings.inoink.sleep_screen = SleepScreen::CurrentPage;
    let fb = draw(&mut e, IntermKind::Suspend);
    let grey = plato_core::color::GRAY08.rgb();
    assert_eq!(px(&fb, 1, 1), grey, "the page is left alone");
    assert_eq!(px(&fb, W / 2, H / 2), grey);
    let bottom: Vec<_> = (H * 3 / 4..H).map(|y| px(&fb, W / 2, y)).collect();
    assert!(bottom.contains(&WHITE.rgb()) && bottom.contains(&BLACK.rgb()), "the label near the bottom");
}

#[test]
fn a_picture_is_drawn_over_the_page() {
    let mut e = env();
    e.context.settings.inoink.sleep_screen = SleepScreen::Picture;
    let grey = plato_core::color::GRAY08.rgb();
    // Without pictures it is the current page.
    let fb = draw(&mut e, IntermKind::Suspend);
    assert_eq!(px(&fb, W / 2, H / 2), grey);

    let dir = sleep::screensaver_dir(&e.context.inoink.data_dir);
    assert_eq!(dir, e.dir.path().join("screensaver"));
    std::fs::create_dir_all(&dir).unwrap();
    // A square, opaque red picture: it fits the width and is centred.
    write_png(&dir.join("red.png"), 10, 10, [255, 0, 0, 255]);
    std::fs::write(dir.join("._red.png"), b"not a png").unwrap();
    std::fs::write(dir.join("notes.txt"), b"ignored").unwrap();
    assert_eq!(sleep::pictures(&dir), vec![dir.join("red.png")]);
    let fb = draw(&mut e, IntermKind::Suspend);
    assert_eq!(px(&fb, W / 2, H / 2), [255, 0, 0]);
    assert_eq!(px(&fb, 1, 1), grey, "outside the picture the page shows");

    // A transparent picture leaves the page visible through it.
    std::fs::remove_file(dir.join("red.png")).unwrap();
    write_png(&dir.join("clear.png"), 10, 10, [255, 0, 0, 0]);
    let fb = draw(&mut e, IntermKind::Suspend);
    assert_eq!(px(&fb, W / 2, H / 2), grey);

    // A translucent one is blended once, also when part of the screen is drawn again.
    std::fs::remove_file(dir.join("clear.png")).unwrap();
    write_png(&dir.join("shade.png"), 10, 10, [0, 0, 0, 128]);
    let mut fb = Pixmap::new(W, H, 3);
    let rect = fb.rect();
    fb.draw_rectangle(&rect, plato_core::color::GRAY08);
    let interm = Intermission::new(rect, IntermKind::Suspend, &mut e.context);
    interm.render(&mut fb, rect, &mut e.context.fonts);
    let shaded = px(&fb, W / 2, H / 2);
    assert!(shaded[0] < grey[0] && shaded[0] > 0, "{shaded:?}");
    let corner = rect![0, H as i32 / 2 - 20, 20, H as i32 / 2 + 20];
    interm.render(&mut fb, corner, &mut e.context.fonts);
    assert_eq!(px(&fb, W / 2, H / 2), shaded);
    std::fs::remove_file(dir.join("shade.png")).unwrap();

    // A broken file is skipped.
    std::fs::write(dir.join("broken.png"), b"not a png").unwrap();
    let rect = e.context.fb.rect();
    assert!(sleep::random_picture(&mut e.context, &rect).is_none());
}

#[test]
fn the_logo_choice_keeps_platos_screen() {
    let mut e = env();
    e.context.settings.inoink.sleep_screen = SleepScreen::Plato;
    let fb = draw(&mut e, IntermKind::Suspend);
    assert_eq!(px(&fb, 1, 1), WHITE.rgb());
    let fb = draw(&mut e, IntermKind::PowerOff);
    assert_eq!(px(&fb, 1, 1), BLACK.rgb());
}

// ---- Article sleep screen ------------------------------------------------------------------

use inoink::cache::{Cache, CacheConfig, Control};
use inoink::content::images::{Fetched, Fetcher};
use inoink::model::ArticleId;
use plato_core::geom::{CycleDir, Rectangle};
use plato_core::view::inoink::actions::{open_article, OpenResult};
use plato_core::view::inoink::sleep::ArticleCover;
use plato_core::view::reader::Reader;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// The cover pictures: an opaque blue photo of 800 x 500.
const PHOTO: [u8; 3] = [20, 40, 220];

fn png_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let data: Vec<u8> = (0..w * h).flat_map(|_| rgb).collect();
        writer.write_image_data(&data).unwrap();
    }
    out
}

struct Photos;
impl Fetcher for Photos {
    fn get(&self, url: &url::Url, _m: usize) -> inoink::Result<Fetched> {
        let (w, h) = if url.path().contains("icon") { (40, 40) } else { (800, 500) };
        Ok(Fetched { status: 200, content_type: Some("image/png".into()), location: None, body: png_bytes(w, h, PHOTO) })
    }
}

/// Article 10 has an icon then a photo; article 11 only text; both long enough to page.
fn article_env() -> Env {
    let e = env();
    let data = e.context.inoink.data_dir.clone();
    drop(e.context);
    let body: String = (0..80).map(|i| format!("<p>Paragraph {i} of a long article that goes on for several pages of text.</p>")).collect();
    {
        let mut store = Store::open(&data.join("inoink.db"), "local").unwrap();
        let cache = Cache::new(&data.join("cache"), "local", CacheConfig::default());
        let ctl = Control::new(Arc::new(AtomicBool::new(false)));
        for (id, title, origin, html) in [
            (10u64, "A photo story", "The Daily Example", format!("<img src=\"https://img.example/icon.png\"><p>Lead.</p><img src=\"https://img.example/photo.png\">{body}")),
            (11, "  A   story   told   in   words only  ", "   ", body.clone()),
        ] {
            let mut r = rec(id, false);
            r.title = title.into();
            r.origin_title = origin.into();
            r.summary_html = html;
            store.upsert_article(&r, 0).unwrap();
            cache.cache_article(&mut store, &Photos, ArticleId(id), &ctl).unwrap();
        }
        store.checkpoint().unwrap();
    }
    let mut settings = Settings::default();
    settings.inoink.data_dir = data;
    let (tx, _rx) = mpsc::channel();
    let inoink = InoInk::open(&settings.inoink, tx, false).unwrap();
    let fb = Box::new(Pixmap::new(W, H, 3));
    let context = Context::new(fb, None, inoink, settings, Fonts::load().unwrap(), Box::new(FakeBattery::new()), Box::new(LightLevels::default()), Box::new(0u16));
    Env { dir: e.dir, context }
}

fn reader(e: &mut Env, id: u64) -> Reader {
    let OpenResult::Ready(article) = open_article(&mut e.context, ArticleId(id)) else { panic!("cached") };
    let (tx, _rx) = mpsc::channel();
    let mut r = Reader::new_article(e.context.fb.rect(), &article, &tx, &mut e.context).unwrap();
    r.handle_event(&plato_core::view::Event::Update(plato_core::framebuffer::UpdateMode::Partial), &tx, &mut Default::default(), &mut Default::default(), &mut e.context);
    r
}

/// The sleep screen for `view`, drawn over a mid grey page.
fn draw_over(e: &mut Env, view: &dyn View, kind: IntermKind) -> Pixmap {
    let mut fb = Pixmap::new(W, H, 3);
    let rect = fb.rect();
    fb.draw_rectangle(&rect, plato_core::color::GRAY08);
    let interm = Intermission::for_view(rect, kind, view, &mut e.context);
    interm.render(&mut fb, rect, &mut e.context.fonts);
    fb
}

fn count(fb: &Pixmap, rgb: [u8; 3]) -> usize {
    (0..H).flat_map(|y| (0..W).map(move |x| (x, y))).filter(|&(x, y)| px(fb, x, y) == rgb).count()
}

#[test]
fn the_article_choice_is_its_own_and_unset_by_default() {
    assert_eq!(Settings::default().inoink.article_sleep_screen, None);
    let out = toml::to_string(&Settings::default()).unwrap();
    assert!(!out.contains("article-sleep-screen"), "unset is not written");
    let s: Settings = toml::from_str("[inoink]\narticle-sleep-screen = \"magazine\"\n").unwrap();
    assert_eq!((s.inoink.sleep_screen, s.inoink.article_sleep_screen), (SleepScreen::StatusCard, Some(SleepScreen::Magazine)));
    let s: Settings = toml::from_str("[inoink]\nsleep-screen = \"plato\"\n").unwrap();
    assert_eq!(s.inoink.article_sleep_screen, None, "older settings keep following the general choice");

    let mut e = env();
    let entries = manage::article_sleep_screen_entries(&e.context);
    let radios: Vec<(String, bool)> = entries
        .iter()
        .filter_map(|k| match k {
            EntryKind::RadioButton(l, EntryId::InoInk(InoInkEntry::SetArticleSleepScreen(_)), on) => Some((l.clone(), *on)),
            _ => None,
        })
        .collect();
    let labels: Vec<&str> = radios.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["Same as general", "Magazine cover", "Status card", "Current page", "Picture over the page", "Logo"]);
    assert_eq!(radios.iter().filter(|(_, on)| *on).map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["Same as general"]);
    // The general menu does not offer the cover.
    assert!(!manage::sleep_screen_entries(&e.context).iter().any(|k| k.text() == "Magazine cover"));

    manage::apply(&mut e.context, &InoInkEntry::SetArticleSleepScreen(Some(SleepScreen::Magazine)), None).unwrap();
    assert_eq!(e.context.settings.inoink.article_sleep_screen, Some(SleepScreen::Magazine));
    assert_eq!(e.context.inoink.settings.article_sleep_screen, Some(SleepScreen::Magazine));
    assert_eq!(e.context.settings.inoink.sleep_screen, SleepScreen::StatusCard, "the general choice stays");
    let on: Vec<String> = manage::article_sleep_screen_entries(&e.context)
        .into_iter()
        .filter_map(|k| match k {
            EntryKind::RadioButton(l, _, true) => Some(l),
            _ => None,
        })
        .collect();
    assert_eq!(on, ["Magazine cover"]);
    manage::apply(&mut e.context, &InoInkEntry::SetArticleSleepScreen(None), None).unwrap();
    assert_eq!(e.context.settings.inoink.article_sleep_screen, None);

    let main = manage::main_menu_entries(&e.context);
    let settings = main.iter().find_map(|k| match k {
        EntryKind::SubMenu(l, sub) if l == "Settings" => Some(sub),
        _ => None,
    }).unwrap();
    let at = settings.iter().position(|k| k.text() == "Sleep screen").unwrap();
    assert_eq!(settings[at + 1].text(), "Article sleep screen");
}

#[test]
fn a_magazine_general_choice_is_just_the_status_card() {
    let mut e = env();
    e.context.settings.inoink.sleep_screen = SleepScreen::Magazine;
    let fb = draw(&mut e, IntermKind::Suspend);
    let card = {
        e.context.settings.inoink.sleep_screen = SleepScreen::StatusCard;
        draw(&mut e, IntermKind::Suspend)
    };
    assert_eq!(fb.data, card.data);
}

#[test]
fn the_cover_shows_the_open_articles_photo_and_progress() {
    let mut e = article_env();
    e.context.settings.inoink.article_sleep_screen = Some(SleepScreen::Magazine);
    let mut r = reader(&mut e, 10);
    let (id, progress, sources) = r.sleep_article().unwrap();
    assert_eq!(id, ArticleId(10));
    assert_eq!(sources.len(), 2, "the icon and the photo, in order");
    let first = progress;
    let (tx, _rx) = mpsc::channel();
    r.handle_event(&plato_core::view::Event::Page(CycleDir::Next), &tx, &mut Default::default(), &mut Default::default(), &mut e.context);
    let (_, later, _) = r.sleep_article().unwrap();
    assert!(later > first, "{first} then {later}");

    let fb = draw_over(&mut e, &r, IntermKind::Suspend);
    assert_eq!(px(&fb, 1, 1), WHITE.rgb(), "an opaque page, not the reader underneath");
    assert_eq!(px(&fb, W - 2, H - 2), WHITE.rgb());
    assert!(count(&fb, PHOTO) > (W * H / 10) as usize, "the photo, not the icon");
    // Portrait: the photo is in the upper half.
    let photo_rows: Vec<u32> = (0..H).filter(|&y| px(&fb, W / 2, y) == PHOTO).collect();
    assert!(*photo_rows.last().unwrap() < H * 3 / 5, "{:?}", photo_rows.last());
    // The progress line is filled as far as the reader's footer says.
    let cover = sleep::gather_article(&e.context, &fb.rect(), ArticleId(10), later, sources_of(&r)).unwrap();
    assert_eq!(cover.percent, (later * 100.0).round() as u8);
    assert_eq!(cover.publication, "The Daily Example");
    // Drawn again, it is the same.
    let interm = Intermission::for_view(fb.rect(), IntermKind::Suspend, &r, &mut e.context);
    let mut again = fb.clone();
    interm.render(&mut again, fb.rect(), &mut e.context.fonts);
    interm.render(&mut again, fb.rect(), &mut e.context.fonts);
    assert_eq!(again.data, fb.data);
}

fn sources_of(r: &Reader) -> &[String] {
    r.sleep_article().unwrap().2
}

#[test]
fn a_cover_without_a_photo_is_all_headline() {
    let mut e = article_env();
    e.context.settings.inoink.article_sleep_screen = Some(SleepScreen::Magazine);
    let r = reader(&mut e, 11);
    assert!(sources_of(&r).is_empty());
    let cover = sleep::gather_article(&e.context, &e.context.fb.rect(), ArticleId(11), 0.0, &[]).unwrap();
    assert_eq!(cover.headline, "A story told in words only");
    assert_eq!(cover.publication, "InoInk");
    assert!(cover.picture.is_none());
    let fb = draw_over(&mut e, &r, IntermKind::Suspend);
    assert_eq!(px(&fb, 1, 1), WHITE.rgb());
    // The headline sits in the middle of the page, with no empty frame above it.
    let inked = |y: u32| (0..W).any(|x| px(&fb, x, y) == BLACK.rgb());
    assert!((H * 2 / 5..H * 3 / 5).any(inked));
}

#[test]
fn only_an_article_in_front_gets_the_article_choice() {
    let mut e = article_env();
    let r = reader(&mut e, 10);
    let general = draw(&mut e, IntermKind::Suspend);
    // Unset: the general screen.
    assert_eq!(draw_over(&mut e, &r, IntermKind::Suspend).data, general.data);
    // Another choice for articles: that one.
    e.context.settings.inoink.article_sleep_screen = Some(SleepScreen::CurrentPage);
    let fb = draw_over(&mut e, &r, IntermKind::Suspend);
    assert_eq!(px(&fb, W / 2, H / 2), plato_core::color::GRAY08.rgb(), "the page stays");
    // Not on the list, nor at power-off.
    e.context.settings.inoink.article_sleep_screen = Some(SleepScreen::Magazine);
    let (tx, _rx) = mpsc::channel();
    let mut rq = plato_core::view::RenderQueue::new();
    let home = plato_core::view::inoink::home::InoInkHome::new(e.context.fb.rect(), &tx, &mut rq, &mut e.context);
    assert_eq!(draw_over(&mut e, &home, IntermKind::Suspend).data, general.data);
    let off = draw_over(&mut e, &r, IntermKind::PowerOff);
    assert_eq!(px(&off, 1, 1), BLACK.rgb(), "power-off keeps its dark card");
    // Details (a reader without an article) gets the general screen too.
    let details = Reader::from_html(e.context.fb.rect(), "<html><body><p>Details</p></body></html>", None, &tx, &mut e.context);
    assert!(details.sleep_article().is_none());
    assert_eq!(draw_over(&mut e, &details, IntermKind::Suspend).data, general.data);
}

#[test]
fn the_cover_fits_long_headlines_in_both_orientations() {
    let mut e = env();
    let long = "Supercalifragilisticexpialidocious".repeat(6) + " and a great many more words that will never all fit on a cover";
    for (w, h) in [(W, H), (H, W)] {
        for picture in [None, Some(sleep::fit(&vec![255u8; 800 * 500 * 4], 800, 500, 300, 300))] {
            let cover = ArticleCover { publication: "Ünïcode Wëekly — a very long publication name indeed".into(), headline: long.clone(), percent: 100, picture };
            let mut fb = Pixmap::new(w, h, 3);
            let rect = fb.rect();
            fb.draw_rectangle(&rect, plato_core::color::GRAY08);
            sleep::render_article_cover(&mut fb, &mut e.context.fonts, &rect, &cover);
            let m = w.min(h) * 6 / 100;
            for y in 0..h {
                for x in (0..m - 1).chain(w - m + 1..w) {
                    assert_eq!(fb.get_pixel(x, y).rgb(), WHITE.rgb(), "{w}x{h} margin at {x},{y}");
                }
            }
            // At 100 % the progress line is black across.
            let row = (h * 4 / 5..h).find(|&y| fb.get_pixel(w / 2, y).rgb() == BLACK.rgb() && fb.get_pixel(m + 2, y).rgb() == BLACK.rgb() && fb.get_pixel(w - m - 3, y).rgb() == BLACK.rgb());
            assert!(row.is_some(), "{w}x{h}");
        }
    }
}

#[test]
fn cover_sources_skip_formulas_duplicates_and_remote_pictures() {
    use plato_core::document::html::HtmlDocument;
    let a = "assets/0123456789abcdef0123456789abcdef.png";
    let b = "assets/fedcba9876543210fedcba9876543210.jpg";
    let html = format!(
        "<html><body><img class=\"inoink-math\" src=\"assets/m.png\"/><img src=\"https://x/y.png\"/><img src=\"{a}\"/><img class=\"x inoink-math-display\" src=\"assets/d.png\"/><img src=\"{a}\"/><img src=\"{b}\"/></body></html>"
    );
    let doc = HtmlDocument::new_from_memory(&html);
    assert_eq!(doc.cover_image_sources(), vec![a.to_string(), b.to_string()]);
}
