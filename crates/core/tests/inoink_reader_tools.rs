//! Reader tools: the image viewer, Return after a jump, highlight styles and the highlight
//! export. Run through scripts/container-run.sh (links MuPDF).

use inoink::cache::{Cache, CacheConfig, Control};
use inoink::content::images::{Fetched, Fetcher};
use inoink::model::*;
use inoink::store::{ArticleRecord, Store};
use inoink::web::{PageDocument, PageEvent, PageFailure, PageLoader, PageOptions, PageStage};
use plato_core::battery::FakeBattery;
use plato_core::context::Context;
use plato_core::device::CURRENT_DEVICE;
use plato_core::font::Fonts;
use plato_core::framebuffer::{Framebuffer, Pixmap};
use plato_core::frontlight::LightLevels;
use plato_core::geom::{Axis, Dir, Point, Rectangle};
use plato_core::gesture::GestureEvent;
use plato_core::settings::Settings;
use plato_core::view::button::Button;
use plato_core::view::inoink::image_view::{ImageView, ZoomStep};
use plato_core::view::inoink::navigation_footer::{footer_rect, FooterSlots};
use plato_core::view::inoink::state::InoInk;
use plato_core::view::inoink::web_page::{apply_page_event, begin_page, web_history_prune_indices, PageState, PageView};
use plato_core::view::{Event, RenderQueue, View};
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

struct NoNet;
impl Fetcher for NoNet {
    fn get(&self, _u: &url::Url, _m: usize) -> inoink::Result<Fetched> {
        Ok(Fetched { status: 404, ..Default::default() })
    }
}

fn rec(id: u64, summary: &str) -> ArticleRecord {
    ArticleRecord {
        id,
        title: format!("Article {id}"),
        origin_stream: "feed/https://x.example/rss".into(),
        origin_title: "X".into(),
        canonical_url: format!("https://x.example/{id}"),
        timestamp_usec: id as i64 * 1_000_000,
        published: id as i64,
        summary_html: summary.to_string(),
        raw_json: "{}".into(),
        categories: vec!["user/1/state/com.google/reading-list".to_string()],
        ..Default::default()
    }
}

struct Env {
    _dir: tempfile::TempDir,
    context: Context,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
}

fn env_with(articles: &[(u64, &str)]) -> Env {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    {
        let mut store = Store::open(&data.join("inoink.db"), "local").unwrap();
        let cache = Cache::new(&data.join("cache"), "local", CacheConfig::default());
        let ctl = Control::new(Arc::new(AtomicBool::new(false)));
        for (id, summary) in articles {
            store.upsert_article(&rec(*id, summary), 0).unwrap();
            cache.cache_article(&mut store, &NoNet, ArticleId(*id), &ctl).unwrap();
        }
        store.checkpoint().unwrap();
    }
    let mut settings = Settings::default();
    settings.inoink.data_dir = data;
    let (tx, rx) = mpsc::channel();
    let inoink = InoInk::open(&settings.inoink, tx.clone(), false).unwrap();
    let fb = Box::new(Pixmap::new(1264, 1680, 3));
    let context = Context::new(fb, None, inoink, settings, Fonts::load().unwrap(), Box::new(FakeBattery::new()), Box::new(LightLevels::default()), Box::new(0u16));
    Env { _dir: dir, context, tx, rx }
}

fn drive(view: &mut dyn View, e: &mut Env, evt: Event) {
    let mut bus = VecDeque::new();
    let mut rq = RenderQueue::new();
    plato_core::view::handle_event(view, &evt, &e.tx, &mut bus, &mut rq, &mut e.context);
    while let Some(b) = bus.pop_front() {
        plato_core::view::handle_event(view, &b, &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context);
    }
}

fn sent(e: &Env) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(evt) = e.rx.try_recv() {
        out.push(evt);
    }
    out
}

fn tap(x: i32, y: i32) -> Event {
    Event::Gesture(GestureEvent::Tap(Point::new(x, y)))
}

fn tap_rect(r: Rectangle) -> Event {
    let c = r.center();
    tap(c.x, c.y)
}

fn native_zoom_gestures(axis: Axis, starts: [Point; 2]) -> [Event; 2] {
    let center = (starts[0] + starts[1]) / 2;
    let starts = Some(starts);
    [
        Event::Gesture(GestureEvent::Spread { axis, center, factor: 2.0, starts }),
        Event::Gesture(GestureEvent::Pinch { axis, center, factor: 0.75, starts }),
    ]
}

// ---- image viewer --------------------------------------------------------------------------

fn image(e: &Env) -> std::path::PathBuf {
    let path = e.context.inoink.data_dir.join("picture.png");
    let mut img = Pixmap::new(400, 300, 3);
    img.draw_rectangle(&plato_core::geom::Rectangle::new(Point::new(0, 0), Point::new(200, 150)), plato_core::color::BLACK);
    img.save(path.to_str().unwrap()).unwrap();
    path
}

fn footer_slots(v: &dyn View) -> FooterSlots {
    FooterSlots::new(footer_rect(*v.rect(), CURRENT_DEVICE.dpi), false)
}

fn button_at(v: &dyn View, point: Point) -> &Button {
    v.children().iter().filter_map(|c| c.downcast_ref::<Button>())
        .find(|b| b.rect().includes(point)).expect("button at point")
}

fn zoom_button(v: &ImageView, step: ZoomStep) -> &Button {
    let center = footer_slots(v).center;
    let numerator = match step {
        ZoomStep::Out => 1,
        ZoomStep::Fit => 3,
        ZoomStep::In => 5,
    };
    button_at(v, Point::new(center.min.x + numerator * center.width() as i32 / 6, center.center().y))
}

fn image_area(v: &ImageView) -> Rectangle {
    let rect = v.rect();
    Rectangle::new(rect.min, Point::new(rect.max.x, footer_slots(v).back.min.y))
}

fn normalized_image_center(v: &ImageView) -> (f32, f32) {
    let (w, h) = v.rendered_size().unwrap();
    let area = image_area(v);
    let offset = v.offset();
    ((offset.x as u32 + area.width().min(w) / 2) as f32 / w as f32,
     (offset.y as u32 + area.height().min(h) / 2) as f32 / h as f32)
}

fn queued_tap(view: &mut dyn View, rect: Rectangle, e: &mut Env) -> Vec<Event> {
    let mut bus = VecDeque::new();
    plato_core::view::handle_event(view, &tap_rect(rect), &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context);
    bus.into_iter().collect()
}

// Render through the same view traversal as the render queue, onto an existing framebuffer.
fn render_full(view: &dyn View, fb: &mut Pixmap, fonts: &mut Fonts) {
    let ids = [(view.id(), vec![*view.rect()])].into_iter().collect();
    plato_core::view::render(view, false, &ids, &mut Vec::new(), &mut Vec::new(), fb, fonts, &mut Vec::new());
}

#[test]
fn image_viewer_repaints_dirty_screen_and_controls() {
    use plato_core::color::{BLACK, WHITE};

    let mut e = env_with(&[]);
    let path = image(&e);
    let rect = e.context.fb.rect();
    let v = ImageView::new(rect, path, &mut e.context);
    let mut fb = Pixmap::new(rect.width(), rect.height(), 3);
    fb.clear(BLACK); // Old article and toast pixels.
    render_full(&v, &mut fb, &mut e.context.fonts);

    assert_eq!(fb.get_pixel(1000, 250).rgb(), WHITE.rgb(), "old article pixels cleared above image");
    assert_eq!(fb.get_pixel(100, 500).rgb(), BLACK.rgb(), "image is drawn");
    assert_eq!(fb.get_pixel(1000, 500).rgb(), WHITE.rgb(), "white part of image is drawn");
    let button = *zoom_button(&v, ZoomStep::In).rect();
    assert!((button.min.y..button.max.y).any(|y| (button.min.x..button.max.x).any(|x| fb.get_pixel(x as u32, y as u32).rgb() != WHITE.rgb())), "zoom control is drawn");
}

#[test]
fn image_notification_transfers_expires_and_stays_out_of_history() {
    use plato_core::framebuffer::UpdateMode;
    use plato_core::view::common::{locate, locate_by_id, transfer_notifications};
    use plato_core::view::notification::{show_notification, Notification};
    use plato_core::view::{process_render_queue, RenderData};
    use std::time::Duration;

    let mut e = env_with(&[(1, "<p>Old article</p>")]);
    let mut reader = open_reader(&mut e, 1);
    let mut rq = RenderQueue::new();
    show_notification(&mut reader, "Loading image".into(), &e.tx, &mut rq, &mut e.context);
    let notif_id = reader.child(locate::<Notification>(&reader).unwrap()).view_id().unwrap();
    let notif_rect = *reader.child(locate::<Notification>(&reader).unwrap()).rect();
    let rect = e.context.fb.rect();
    rq.add(RenderData::new(reader.id(), rect, UpdateMode::Full));
    process_render_queue(&reader, &mut rq, &mut e.context, &mut Vec::new());

    let path = image(&e);
    let mut viewer = ImageView::new(rect, path, &mut e.context);
    transfer_notifications(&mut reader, &mut viewer, &mut rq, &mut e.context);
    assert!(locate::<Notification>(&reader).is_none(), "history does not keep the toast");
    assert!(locate_by_id(&viewer, notif_id).is_some());
    rq.add(RenderData::new(viewer.id(), rect, UpdateMode::Full));
    process_render_queue(&viewer, &mut rq, &mut e.context, &mut Vec::new());

    // The app routes the timer's Close to the active view and exposes the covered area.
    let close = loop {
        let event = e.rx.recv_timeout(Duration::from_secs(6)).expect("notification expiry");
        if matches!(event, Event::Close(id) if id == notif_id) { break event; }
    };
    if let Event::Close(id) = close {
        let index = locate_by_id(&viewer, id).expect("active notification");
        viewer.children_mut().remove(index);
        rq.add(RenderData::expose(notif_rect, UpdateMode::Gui));
    }
    process_render_queue(&viewer, &mut rq, &mut e.context, &mut Vec::new());
    assert!(locate::<Notification>(&viewer).is_none());
    let snapshot = e.context.inoink.data_dir.join("expired.png");
    e.context.fb.save(snapshot.to_str().unwrap()).unwrap();
    let actual = Pixmap::from_png(&snapshot).unwrap();
    let mut expected = Pixmap::new(rect.width(), rect.height(), 3);
    render_full(&viewer, &mut expected, &mut e.context.fonts);
    for y in notif_rect.min.y..notif_rect.max.y {
        for x in notif_rect.min.x..notif_rect.max.x {
            assert_eq!(actual.get_pixel(x as u32, y as u32).rgb(), expected.get_pixel(x as u32, y as u32).rgb(), "toast pixel at {x},{y}");
        }
    }
    // Going Back restores the reader, without resurrecting the expired notification.
    assert!(locate::<Notification>(&reader).is_none());
}

#[test]
fn image_viewer_fits_then_zooms_with_pinches_and_buttons() {
    let mut e = env_with(&[]);
    let path = image(&e);
    let rect = e.context.fb.rect();
    let mut v = ImageView::new(rect, path, &mut e.context);
    // 400x300 fits 1264 wide: scale 3.16.
    assert_eq!(v.zoom(), 1.0);
    assert_eq!(v.rendered_size(), Some((1264, 948)));
    assert!(zoom_button(&v, ZoomStep::Out).disabled && zoom_button(&v, ZoomStep::Fit).disabled, "Zoom out and Fit are off at fit");
    assert!(!zoom_button(&v, ZoomStep::In).disabled, "Zoom in is on");
    let slots = footer_slots(&v);
    let cells = [ZoomStep::Out, ZoomStep::Fit, ZoomStep::In].map(|step| *zoom_button(&v, step).rect());
    assert_eq!(cells[0].min, slots.center.min);
    assert_eq!(cells[2].max, slots.center.max);
    assert!(cells.iter().all(|cell| cell.height() == slots.back.height()));
    assert!(cells.windows(2).all(|pair| pair[0].max.x == pair[1].min.x && pair[0].width().abs_diff(pair[1].width()) <= 1));

    let viewport = image_area(&v);
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Spread { axis: Axis::Diagonal, center: viewport.center(), factor: 2.0, starts: None }));
    assert!((v.zoom() - 2.0).abs() < 0.01);
    assert_eq!(v.rendered_size(), Some((2528, 1896)));
    // The image centre stays at the viewport centre (rounding odd-sized bands to whole pixels).
    assert!((v.offset().x - 632).abs() <= 1);
    assert!((v.offset().y - (1896 - viewport.height() as i32) / 2).abs() <= 1);

    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Pinch { axis: Axis::Diagonal, center: viewport.center(), factor: 0.75, starts: None }));
    assert!((v.zoom() - 1.5).abs() < 0.01);

    // The buttons step the zoom up to the limit, and Fit goes back.
    let zoom_in = *zoom_button(&v, ZoomStep::In).rect();
    for _ in 0..6 {
        drive(&mut v, &mut e, tap_rect(zoom_in));
    }
    assert_eq!(v.zoom(), v.max_zoom());
    assert!(v.max_zoom() <= plato_core::view::inoink::image_view::MAX_ZOOM);
    assert!(zoom_button(&v, ZoomStep::In).disabled, "Zoom in is off at the limit");

    // Paint the image background alone: the zoomed black corner extends past the viewport's
    // lower edge in the source pixmap, but must not appear behind the footer controls.
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::SlantedSwipe { dir: plato_core::geom::DiagDir::SouthEast, start: viewport.center(), end: Point::new(10000, 10000) }));
    let mut fb = Pixmap::new(rect.width(), rect.height(), 1);
    v.render(&mut fb, rect, &mut e.context.fonts);
    assert_eq!(fb.get_pixel(100, viewport.max.y as u32 - 1).rgb(), plato_core::color::BLACK.rgb());
    assert_eq!(fb.get_pixel(100, viewport.max.y as u32 + 1).rgb(), plato_core::color::WHITE.rgb());

    let fit = *zoom_button(&v, ZoomStep::Fit).rect();
    drive(&mut v, &mut e, tap_rect(fit));
    assert_eq!(v.zoom(), 1.0);
    drive(&mut v, &mut e, Event::ImageZoom(ZoomStep::In));
    assert!((v.zoom() - 1.5).abs() < 0.01);
    drive(&mut v, &mut e, Event::ImageZoom(ZoomStep::Out));
    assert_eq!(v.zoom(), 1.0);
}

#[test]
fn image_viewer_requires_both_native_zoom_starts_inside_the_viewport() {
    let mut e = env_with(&[]);
    let mut v = ImageView::new(e.context.fb.rect(), image(&e), &mut e.context);
    let viewport = image_area(&v);

    let center = viewport.center();
    let delta = Point::new(100, 100);
    let [spread, pinch] = native_zoom_gestures(Axis::Diagonal, [center - delta, center + delta]);
    drive(&mut v, &mut e, spread);
    assert_eq!(v.zoom(), 2.0);
    drive(&mut v, &mut e, pinch);
    assert_eq!(v.zoom(), 1.5);

    let start_in_footer = Point::new(center.x + 100, viewport.max.y);
    assert!(footer_rect(*v.rect(), CURRENT_DEVICE.dpi).includes(start_in_footer));
    let starts = [center, start_in_footer];
    assert!(viewport.includes((starts[0] + starts[1]) / 2));
    let before = (v.zoom(), v.offset());
    for starts in [starts, [starts[1], starts[0]]] {
        let rotate = Event::Gesture(GestureEvent::Rotate { center: (starts[0] + starts[1]) / 2, quarter_turns: 1, angle: 90.0, starts: Some(starts) });
        assert!(v.handle_event(&rotate, &e.tx, &mut VecDeque::new(), &mut RenderQueue::new(), &mut e.context));
        for gesture in native_zoom_gestures(Axis::Diagonal, starts) {
            let mut rq = RenderQueue::new();
            assert!(plato_core::view::handle_event(&mut v, &gesture, &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context));
            assert!(rq.is_empty());
            assert_eq!((v.zoom(), v.offset()), before);
        }
    }
}

#[test]
fn image_viewer_pans_by_dragging_and_double_tap_toggles() {
    let mut e = env_with(&[]);
    let path = image(&e);
    let rect = e.context.fb.rect();
    let mut v = ImageView::new(rect, path, &mut e.context);

    // Dragging an image that fits does nothing.
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::West, start: Point::new(800, 800), end: Point::new(500, 800) }));
    assert_eq!(v.offset(), Point::new(0, 0));

    // Double tap enlarges around the tap...
    let center = image_area(&v).center();
    drive(&mut v, &mut e, tap(center.x, center.y));
    assert_eq!(v.zoom(), 1.0, "a single tap does nothing");
    drive(&mut v, &mut e, tap(center.x + 2, center.y + 2));
    assert!((v.zoom() - 2.0).abs() < 0.01);
    let at = v.offset();

    // ...the content follows the finger...
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::North, start: Point::new(600, 900), end: Point::new(500, 850) }));
    assert_eq!(v.offset(), Point::new(at.x + 100, at.y + 50));
    let at = v.offset();
    let footer = footer_slots(&v).back;
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::North, start: footer.center(), end: center }));
    assert_eq!(v.offset(), at, "a pan cannot start in the footer");
    assert!(matches!(queued_tap(&mut v, footer, &mut e).as_slice(), [Event::Back]));
    assert!(matches!(queued_tap(&mut v, footer, &mut e).as_slice(), [Event::Back]));
    assert_eq!(v.zoom(), 2.0, "footer taps never become an image double tap");
    // ...stops at the edges...
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::East, start: Point::new(100, 900), end: Point::new(1200, 900) }));
    assert_eq!(v.offset().x, 0);

    // ...and a second double tap fits again.
    drive(&mut v, &mut e, tap(400, 400));
    drive(&mut v, &mut e, tap(400, 400));
    assert_eq!(v.zoom(), 1.0);
    assert_eq!(v.offset(), Point::new(0, 0));
}

#[test]
fn image_viewer_remembers_each_images_zoom() {
    let mut e = env_with(&[]);
    let path = image(&e);
    let rect = e.context.fb.rect();
    let mut v = ImageView::new(rect, path.clone(), &mut e.context);
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Spread { axis: Axis::Diagonal, center: rect.center(), factor: 2.0, starts: None }));
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::North, start: Point::new(600, 900), end: Point::new(500, 700) }));
    let (zoom, offset) = (v.zoom(), v.offset());
    drop(v);

    let again = ImageView::new(rect, path.clone(), &mut e.context);
    assert!((again.zoom() - zoom).abs() < 0.01);
    assert!((again.offset().x - offset.x).abs() <= 2 && (again.offset().y - offset.y).abs() <= 2, "{:?} vs {:?}", again.offset(), offset);

    // Another image starts fitted.
    let other = e.context.inoink.data_dir.join("other.png");
    std::fs::copy(&path, &other).unwrap();
    assert_eq!(ImageView::new(rect, other, &mut e.context).zoom(), 1.0);
    let _ = sent(&e);
}

#[test]
fn image_viewer_remembers_zoom_and_center_clamped_by_resize() {
    let mut e = env_with(&[]);
    let path = image(&e);
    let small = Rectangle::new(Point::new(0, 0), Point::new(600, 600));
    let mut v = ImageView::new(small, path.clone(), &mut e.context);
    for _ in 0..2 {
        drive(&mut v, &mut e, Event::ImageZoom(ZoomStep::In));
    }
    let start = image_area(&v).center();
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::SlantedSwipe { dir: plato_core::geom::DiagDir::SouthEast, start, end: start + 2000 }));
    assert_eq!(v.offset(), Point::new(0, 0));
    let before = normalized_image_center(&v);
    let old_zoom = v.zoom();

    // A larger viewport lowers the pixel-budget zoom limit and cannot stay centred as close to
    // the image's top-left corner.
    let large = Rectangle::new(Point::new(0, 0), Point::new(4000, 4000));
    v.resize(large, &e.tx, &mut RenderQueue::new(), &mut e.context);
    let zoom = v.zoom();
    let center = normalized_image_center(&v);
    assert!(zoom < old_zoom);
    assert!(center.0 > before.0 + 0.1 && center.1 > before.1 + 0.1);
    drop(v);

    // Reopening on the smaller viewport doesn't itself clamp the old zoom or center.
    let again = ImageView::new(small, path, &mut e.context);
    assert_eq!(again.zoom(), zoom);
    let after = normalized_image_center(&again);
    assert!((after.0 - center.0).abs() < 0.005 && (after.1 - center.1).abs() < 0.005, "{center:?} -> {after:?}");
}

#[test]
fn image_rotation_reserves_the_footer_and_preserves_normalized_center() {
    let mut e = env_with(&[]);
    let path = image(&e);
    let rect = e.context.fb.rect();
    let mut v = ImageView::new(rect, path, &mut e.context);
    let fitted = |v: &ImageView| {
        let viewport = image_area(v);
        let (w, h) = v.rendered_size().unwrap();
        assert!(w <= viewport.width() + 1 && h <= viewport.height() + 1);
        assert!(w.abs_diff(viewport.width()) <= 1 || h.abs_diff(viewport.height()) <= 1);
    };
    fitted(&v);
    let center = image_area(&v).center();
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Spread { axis: Axis::Diagonal, center, factor: 2.0, starts: None }));
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::North, start: center, end: Point::new(center.x - 90, center.y - 35) }));
    let before = normalized_image_center(&v);
    let rotated = Rectangle::new(Point::new(0, 0), Point::new(rect.max.y, rect.max.x));
    e.context.display.dims = (rotated.width(), rotated.height());
    v.resize(rotated, &e.tx, &mut RenderQueue::new(), &mut e.context);
    assert_eq!(v.zoom(), 2.0);
    let after = normalized_image_center(&v);
    assert!((after.0 - before.0).abs() < 0.002 && (after.1 - before.1).abs() < 0.002, "{before:?} -> {after:?}");

    // Drag to both lower/right bounds, which stop at the viewport, not the screen bottom.
    let center = image_area(&v).center();
    drive(&mut v, &mut e, Event::Gesture(GestureEvent::SlantedSwipe { dir: plato_core::geom::DiagDir::NorthWest, start: center, end: Point::new(-10000, -10000) }));
    let (w, h) = v.rendered_size().unwrap();
    assert_eq!(v.offset(), Point::new(w.saturating_sub(rotated.width()) as i32, h.saturating_sub(image_area(&v).height()) as i32));
    let fit = *zoom_button(&v, ZoomStep::Fit).rect();
    drive(&mut v, &mut e, tap_rect(fit));
    assert_eq!(v.offset(), Point::new(0, 0));
    fitted(&v);
    assert!(v.rendered_size().unwrap().1.abs_diff(image_area(&v).height()) <= 1, "landscape fit is height-limited");
}

#[test]
fn broken_image_keeps_back_and_disables_zoom() {
    let mut e = env_with(&[]);
    let rect = e.context.fb.rect();
    let path = e.context.inoink.data_dir.join("broken.png");
    std::fs::write(&path, "not an image").unwrap();
    let mut v = ImageView::new(rect, path, &mut e.context);
    assert!(v.rendered_size().is_none());
    for step in [ZoomStep::Out, ZoomStep::Fit, ZoomStep::In] {
        let button = zoom_button(&v, step);
        assert!(button.disabled);
        let rect = *button.rect();
        assert!(queued_tap(&mut v, rect, &mut e).is_empty());
    }
    let back = footer_slots(&v).back;
    assert!(matches!(queued_tap(&mut v, back, &mut e).as_slice(), [Event::Back]));
    let top = v.children().iter().find(|c| c.downcast_ref::<plato_core::view::icon::Icon>().is_some()).map(|c| *c.rect()).expect("top Back");
    assert!(matches!(queued_tap(&mut v, top, &mut e).as_slice(), [Event::Back]));
}

// ---- Return after a jump -------------------------------------------------------------------

use plato_core::document::Location;
use plato_core::view::inoink::actions::{open_article, DocKind, InoInkEntry, OpenResult};
use plato_core::view::reader::Reader;
use plato_core::view::EntryId;

fn long_article() -> String {
    let mut s = String::from("<h2>Intro</h2><p>See the note<a href=\"#fn1\">1</a>.</p>");
    for i in 0..80 {
        s += &format!("<p>Paragraph {i} has enough words in it to fill the page and push the note far away from where it is cited.</p>");
    }
    s += "<h2>Notes</h2><h3>First</h3><p id=\"fn1\">The note.</p>";
    s
}

fn open_reader(e: &mut Env, id: u64) -> Reader {
    let OpenResult::Ready(article) = open_article(&mut e.context, ArticleId(id)) else { panic!("cached article should open") };
    let mut reader = Reader::new_article(e.context.fb.rect(), &article, &e.tx, &mut e.context).expect("reader");
    drive(&mut reader, e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    reader
}

fn page(r: &Reader) -> usize {
    r.page_position().expect("article page").0
}

fn open_comments_fixture(e: &mut Env) -> Reader {
    use inoink::content::discussion::{render_comments, Comment, Discussion, Site, Thread};
    use plato_core::view::inoink::actions::OpenArticle;

    let body = "<p>Readers compare the observations made along the ridge and describe how the landscape changed.</p>".repeat(40);
    let comments = ["rowan", "leslie", "terry"].into_iter().map(|author| Comment {
        author: author.into(), html: body.clone(), time: 1794000000, depth: 0,
    }).collect();
    let thread = Thread { title: "Ridge discussion".into(), count: 3, comments, ..Default::default() };
    let doc = render_comments(&thread, &Discussion { site: Site::HackerNews, id: "1".into() }, "Ridge discussion", 1794003600);
    let path = e.context.inoink.data_dir.join("comments.html");
    std::fs::write(&path, doc.html).unwrap();
    let article = OpenArticle { id: ArticleId(1), path, version: 0, content_hash: "comments:1".into(), offset: None, kind: DocKind::Comments };
    let mut reader = Reader::new_article(e.context.fb.rect(), &article, &e.tx, &mut e.context).unwrap();
    drive(&mut reader, e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    reader
}

fn article_footer(reader: &Reader) -> &dyn View {
    use plato_core::view::ViewId;
    reader.children().iter().find(|c| c.view_id() == Some(ViewId::ArticleFooter)).expect("persistent footer").as_ref()
}

fn reference_px(px: f32) -> i32 {
    (px * f32::from(CURRENT_DEVICE.dpi) / 300.0).round() as i32
}

fn progress_band(row: Rectangle) -> Rectangle {
    let height = reference_px(32.0);
    Rectangle::new(Point::new(row.min.x, row.min.y - height), Point::new(row.max.x, row.min.y))
}

fn has_upper_bar(reader: &Reader) -> bool {
    use plato_core::view::inoink::article_bar::ArticleBar;
    reader.children().iter().any(|v| v.downcast_ref::<ArticleBar>().is_some())
}

#[test]
fn reader_bars_toggle_together_without_repagination() {
    use plato_core::color::WHITE;
    use plato_core::geom::CycleDir;
    use plato_core::view::inoink::state::ReadingQueue;

    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    e.context.inoink.queue = Some(ReadingQueue {
        ids: vec![ArticleId(1)], read_later: false, label: "Queue".into(),
    });
    let article = open_reader(&mut e, 1);
    let comments = open_comments_fixture(&mut e);
    let mut web = Reader::new_web_content(e.context.fb.rect(), &public_page_fixture(REQUESTED, &long), &e.tx, &mut e.context).unwrap();
    drive(&mut web, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Full));
    for mut reader in [article, comments, web] {
        drive(&mut reader, &mut e, Event::Page(CycleDir::Next));
        let before = (reader.location(), reader.page_position());
        let row = footer_rect(*reader.rect(), CURRENT_DEVICE.dpi);
        for visible in [false, true, false, true, false] {
            assert_eq!(has_upper_bar(&reader), visible);
            let footer = article_footer(&reader);
            let band = if visible { progress_band(row) } else {
                Rectangle::new(Point::new(row.min.x, row.max.y - reference_px(32.0)), row.max)
            };
            assert_eq!(footer.rect().min.y, band.min.y);
            let mut fb = Pixmap::new(reader.rect().width(), reader.rect().height(), 1);
            footer.render(&mut fb, *footer.rect(), &mut e.context.fonts);
            let inset = reference_px(16.0);
            let y = band.center().y as u32;
            assert_ne!(fb.get_pixel((band.min.x + inset) as u32, y), WHITE);
            assert_ne!(fb.get_pixel((band.max.x - inset - 1) as u32, y), WHITE);
            assert_eq!((reader.location(), reader.page_position()), before);
            let center = reader.rect().center();
            drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(center)));
        }
        assert!(has_upper_bar(&reader));
        let back = FooterSlots::new(row, false).back;
        assert!(matches!(queued_tap(&mut reader, back, &mut e).as_slice(), [Event::Back]));
        drive(&mut reader, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
        sent(&e);
        let events = queued_tap(&mut reader, back, &mut e);
        assert!(!events.iter().any(|event| matches!(event, Event::Back | Event::Select(_))),
                "the former Back target is document input while controls are hidden");
        assert!(sent(&e).iter().all(|event| !matches!(event, Event::Back)));
        assert!(reader.location() < before.0, "the hidden Back position turns the page");
    }
}

#[test]
fn bottom_edge_content_is_tappable_only_when_article_footer_is_hidden() {
    use plato_core::view::inoink::actions::OpenArticle;
    use plato_core::view::ViewId;

    const URL: &str = "https://linked.example/bottom-edge";
    for is_image in [false, true] {
        let mut e = env_with(&[(1, "<p>Fixture</p>")]);
        e.context.settings.reader.margin_width = 0;
        let picture = image(&e);
        let item = if is_image {
            "<p><img src=\"picture.png\" /></p>".to_string()
        } else {
            format!("<a href=\"{URL}\">A wide link across the page for the bottom edge regression test </a>")
        };
        let path = e.context.inoink.data_dir.join("bottom-edge.html");
        std::fs::write(&path, format!("<html><body>{}</body></html>", item.repeat(100))).unwrap();
        let article = OpenArticle { id: ArticleId(1), path, version: 0, content_hash: "bottom-edge".into(), offset: None, kind: DocKind::Article };
        let matches_content = |events: &[Event]| events.iter().any(|event| match event {
            Event::OpenWebPage(url) => !is_image && url == URL,
            Event::OpenImage(path) => is_image && *path == picture,
            _ => false,
        });
        // Vary the viewport height so real paginated content intersects the action row.
        let mut found = false;
        for height in (1450..=1680).step_by(5) {
            let rect = Rectangle::new(Point::new(0, 0), Point::new(1264, height));
            let mut hidden = Reader::new_article(rect, &article, &e.tx, &mut e.context).unwrap();
            drive(&mut hidden, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
            let row = footer_rect(rect, CURRENT_DEVICE.dpi);
            for y in (row.min.y - reference_px(32.0) + 1..row.max.y - reference_px(32.0)).step_by(2) {
                sent(&e);
                drive(&mut hidden, &mut e, tap(500, y));
                let events = sent(&e);
                if matches_content(&events) {
                    let hit = Point::new(500, y);
                    assert!(!article_footer(&hidden).rect().includes(hit));
                    drive(&mut hidden, &mut e, Event::Toggle(ViewId::TopBottomBars));
                    assert!(article_footer(&hidden).rect().includes(hit));
                    sent(&e);
                    drive(&mut hidden, &mut e, tap(hit.x, hit.y));
                    assert!(!matches_content(&sent(&e)), "visible footer must occlude the underlying content");
                    found = true;
                    break;
                }
                if has_upper_bar(&hidden) {
                    drive(&mut hidden, &mut e, Event::Toggle(ViewId::TopBottomBars));
                }
            }
            if found { break; }
        }
        assert!(found, "real content must intersect the action overlay (image={is_image})");
    }
}

#[test]
fn article_swipe_threshold_is_independent_of_bar_visibility() {
    use plato_core::view::inoink::state::ReadingQueue;
    let long = long_article();
    for visible in [false, true] {
        let mut e = env_with(&[(1, &long), (2, &long)]);
        e.context.inoink.queue = Some(ReadingQueue { ids: vec![ArticleId(1), ArticleId(2)], read_later: false, label: "Queue".into() });
        let mut reader = open_reader(&mut e, 1);
        if visible { drive(&mut reader, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars)); }
        let threshold = (reader.rect().height() as i32 - reference_px(32.0)) / 5;
        let start = reader.rect().center();
        sent(&e);
        for (distance, expected) in [(threshold - 10, false), (threshold, true)] {
            drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Swipe { dir: Dir::North, start, end: Point::new(start.x, start.y - distance) }));
            assert_eq!(sent(&e).iter().any(|event| matches!(event, Event::OpenNext(_))), expected);
        }
    }
}

#[test]
fn tiny_visible_footer_keeps_full_width_progress() {
    use plato_core::color::WHITE;
    let mut e = env_with(&[(1, "<p>Text</p>")]);
    let mut reader = open_reader(&mut e, 1);
    drive(&mut reader, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
    let rect = Rectangle::new(Point::new(0, 0), Point::new(600, 140));
    let footer = reader.children_mut().iter_mut().find(|c| c.view_id() == Some(plato_core::view::ViewId::ArticleFooter)).unwrap();
    footer.resize(rect, &e.tx, &mut RenderQueue::new(), &mut e.context);
    let mut fb = Pixmap::new(600, 140, 1);
    footer.render(&mut fb, rect, &mut e.context.fonts);
    let progress_height = reference_px(32.0).min(140);
    let row_height = reference_px(121.0).min(140 - progress_height);
    let y = 140 - row_height - progress_height + progress_height / 2;
    let inset = reference_px(16.0);
    assert_ne!(fb.get_pixel(inset as u32, y as u32), WHITE);
    assert_ne!(fb.get_pixel((600 - inset - 1) as u32, y as u32), WHITE);
}

#[test]
fn footer_back_centers_visible_ink_with_an_em_scaled_gap() {
    use plato_core::font::{font_from_style, LIST_META};
    use plato_core::view::{THICKNESS_SMALL, ViewId};

    let mut e = env_with(&[(1, "<p>Text</p>")]);
    let mut reader = open_reader(&mut e, 1);
    drive(&mut reader, &mut e, Event::Toggle(ViewId::TopBottomBars));
    let em = font_from_style(&mut e.context.fonts, &LIST_META, CURRENT_DEVICE.dpi).em();
    let expected_gap = (0.4 * f32::from(em)).round() as i32;
    let footer = article_footer(&reader);
    let back = footer_slots(&reader).back;
    let mut fb = Pixmap::new(reader.rect().width(), reader.rect().height(), 1);
    footer.render(&mut fb, *footer.rect(), &mut e.context.fonts);
    let rows = back.min.y + reference_px(THICKNESS_SMALL).max(1)..back.max.y;
    let ink = |x, y| fb.get_pixel(x as u32, y as u32).gray() < 255;
    let columns: Vec<i32> = (back.min.x..back.max.x).filter(|&x| rows.clone().any(|y| ink(x, y))).collect();
    // The biggest run of empty columns separates the arrow from the word, not two letters.
    let [arrow_end, text_start] = columns.windows(2).max_by_key(|pair| pair[1] - pair[0]).unwrap() else { unreachable!() };
    assert_eq!(text_start - arrow_end - 1, expected_gap);
    let left = columns[0];
    let right = *columns.last().unwrap() + 1;
    assert!(((left - back.min.x) - (back.max.x - right)).abs() <= 1, "centered group");
    for (left, right) in [(left, arrow_end + 1), (*text_start, right)] {
        let mut ys = rows.clone().filter(|&y| (left..right).any(|x| ink(x, y)));
        let top = ys.next().unwrap();
        let bottom = ys.next_back().unwrap() + 1;
        assert!(((top - back.min.y) - (back.max.y - bottom)).abs() <= 1, "centered ink vertically");
    }
}

#[test]
fn article_and_link_title_ink_uses_the_former_back_slot() {
    use plato_core::color::BLACK;
    use plato_core::view::{inoink::article_bar::ArticleBar, label::Label};

    let mut e = env_with(&[]);
    let side = reference_px(121.0);
    let rect = Rectangle::new(Point::new(17, 10), Point::new(1017, 10 + side));
    let padding = reference_px(16.0);
    let title = "Field notes from a long walk along the ridge";
    for (mut bar, action_slots) in [
        (ArticleBar::new(rect, ArticleId(1), title.into(), false, None, &mut e.context), 4),
        (ArticleBar::for_web(rect, title.into()), 1),
    ] {
        let title = bar.children().iter().filter_map(|c| c.downcast_ref::<Label>())
            .min_by_key(|label| label.rect().min.x).unwrap();
        assert_eq!(*title.rect(), Rectangle::new(
            Point::new(rect.min.x + padding, rect.min.y),
            Point::new(rect.max.x - action_slots * side, rect.max.y),
        ));
        let mut fb = Pixmap::new(1034, (rect.max.y + 10) as u32, 1);
        fb.clear(BLACK);
        render_full(&bar, &mut fb, &mut e.context.fonts);
        let ink = |x, y| fb.get_pixel(x as u32, y as u32).gray() < 255;
        assert!((rect.min.x..rect.min.x + padding).all(|x| (rect.min.y..rect.max.y).all(|y| !ink(x, y))), "left padding repaints white");
        assert!((rect.min.x + padding..rect.min.x + side).any(|x| (rect.min.y..rect.max.y).any(|y| ink(x, y))), "title ink reclaims the old Back slot");
        for x in [rect.min.x, title.rect().center().x] {
            let mut bus = VecDeque::new();
            assert!(plato_core::view::handle_event(&mut bar, &tap(x, rect.center().y), &e.tx, &mut bus, &mut RenderQueue::new(), &mut e.context));
            assert!(bus.is_empty());
        }
    }
}

#[test]
fn always_neighbor_titles_reserve_a_noninteractive_band() {
    use plato_core::color::{BLACK, WHITE};
    use plato_core::settings::QueueTitles;
    use plato_core::view::inoink::state::ReadingQueue;

    let long = long_article();
    let mut e = env_with(&[(1, &long), (2, &long), (3, &long)]);
    e.context.settings.inoink.queue_titles = QueueTitles::Always;
    let mut single = open_reader(&mut e, 1);
    let row = footer_rect(*single.rect(), CURRENT_DEVICE.dpi);
    let progress = Rectangle::new(Point::new(row.min.x, row.max.y - reference_px(32.0)), row.max);
    assert_eq!(article_footer(&single).rect().min, progress.min, "no title band without a neighbor");
    drive(&mut single, &mut e, Event::Back);
    e.context.inoink.queue = Some(ReadingQueue {
        ids: vec![ArticleId(2), ArticleId(1), ArticleId(3)], read_later: false,
        label: "A very long collection label for this frozen reading queue".into(),
    });
    let mut queued = open_reader(&mut e, 1);
    let footer = article_footer(&queued);
    let actual = *footer.rect();
    let top = progress.min.y - reference_px(64.0);
    assert_eq!(actual.min.y, top);
    let band = Rectangle::new(actual.min, Point::new(actual.max.x, progress.min.y));
    let mut fb = Pixmap::new(queued.rect().width(), queued.rect().height(), 1);
    footer.render(&mut fb, actual, &mut e.context.fonts);
    for (left, right) in [(band.min.x, band.center().x), (band.center().x, band.max.x)] {
        assert!((band.min.y..band.max.y).any(|y|
            (left..right).any(|x| fb.get_pixel(x as u32, y as u32) == BLACK)),
            "both neighbor titles render above progress");
    }
    assert!((progress.min.x..progress.max.x).all(|x| fb.get_pixel(x as u32, progress.min.y as u32) == WHITE),
            "the progress band starts clear of the titles");
    let old_location = queued.location();
    sent(&e);
    assert!(queued_tap(&mut queued, band, &mut e).is_empty());
    assert!(sent(&e).is_empty());
    assert_eq!(queued.location(), old_location);
}

#[test]
fn reader_ignores_native_zoom_from_the_footer_and_title_band() {
    use plato_core::settings::QueueTitles;
    use plato_core::view::inoink::state::ReadingQueue;

    let long = long_article();
    let mut e = env_with(&[(1, &long), (2, &long)]);
    e.context.settings.inoink.queue_titles = QueueTitles::Always;
    e.context.inoink.queue = Some(ReadingQueue {
        ids: vec![ArticleId(1), ArticleId(2)], read_later: false, label: "Queue".into(),
    });
    let mut reader = open_reader(&mut e, 1);
    for visible in [false, true] {
        if visible {
            drive(&mut reader, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
        }
        let footer = *article_footer(&reader).rect();
        let row = footer_rect(*reader.rect(), CURRENT_DEVICE.dpi);
        let content = Rectangle::new(reader.rect().min, Point::new(footer.max.x, footer.min.y));
        let title_start = Point::new(row.center().x, footer.min.y);
        assert!(footer.includes(title_start));
        if visible {
            assert!(!row.includes(title_start));
        }
        let mut origins = vec![title_start, footer.center()];
        if visible {
            origins.extend([progress_band(row).center(), row.center()]);
        }
        let before = (reader.location(), reader.page_position());
        for outside in origins {
            let starts = [content.center(), outside];
            assert!(content.includes((starts[0] + starts[1]) / 2));
            let rotate = Event::Gesture(GestureEvent::Rotate { center: (starts[0] + starts[1]) / 2, quarter_turns: 1, angle: 90.0, starts: Some(starts) });
            let mut rq = RenderQueue::new();
            sent(&e);
            assert!(reader.handle_event(&rotate, &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context));
            assert!(sent(&e).is_empty(), "footer-origin rotation must not rotate the display");
            for axis in [Axis::Horizontal, Axis::Vertical, Axis::Diagonal] {
                for gesture in native_zoom_gestures(axis, starts) {
                    // Hit the reader directly: the content midpoint wouldn't be consumed by the footer.
                    let mut rq = RenderQueue::new();
                    assert!(reader.handle_event(&gesture, &e.tx, &mut VecDeque::new(), &mut rq, &mut e.context));
                    assert!(rq.is_empty(), "a fit, scroll or zoom mode change would redraw the page");
                    assert_eq!((reader.location(), reader.page_position()), before);
                }
            }
        }
    }
}

#[test]
fn a_footnote_jump_offers_return_to_the_page() {
    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    let mut reader = open_reader(&mut e, 1);
    assert_eq!(page(&reader), 0);
    assert!(reader.return_label().is_none());
    assert!(reader.page_position().unwrap().1 > 3, "the note is pages away");

    // Following the note's link (a local URI) jumps and offers the way back.
    drive(&mut reader, &mut e, Event::GoToLocation(Location::LocalUri(0, "#fn1".into())));
    assert_eq!(page(&reader), reader.page_position().unwrap().1 - 1);
    assert_eq!(reader.return_label(), Some("Return to page 1"));

    let pill = reader.return_rect().expect("Return is shown");
    assert!(pill.max.y < 120, "in the top margin: {pill:?}");
    drive(&mut reader, &mut e, tap_rect(pill));
    assert_eq!(page(&reader), 0);
    assert!(reader.return_label().is_none() && reader.return_rect().is_none());

    drive(&mut reader, &mut e, Event::GoToLocation(Location::LocalUri(0, "#fn1".into())));
    let location = reader.location();
    let middle = reader.rect().center();
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::Tap(middle)));
    let back = footer_slots(&reader).back;
    assert!(matches!(queued_tap(&mut reader, back, &mut e).as_slice(), [Event::Back]));
    assert_eq!(reader.location(), location, "screen Back did not take the internal Return");
    let store = e.context.inoink.store().unwrap();
    assert_eq!(store.position(ArticleId(1)).unwrap().unwrap().offset, location as u64);
    assert!(!store.is_leased(ArticleId(1)).unwrap());
}

#[test]
fn return_goes_away_when_held_or_when_paging_back() {
    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    let mut reader = open_reader(&mut e, 1);
    drive(&mut reader, &mut e, Event::GoToLocation(Location::LocalUri(0, "#fn1".into())));
    let pill = reader.return_rect().unwrap();
    drive(&mut reader, &mut e, Event::Gesture(GestureEvent::HoldFingerShort(pill.center(), 0)));
    assert!(reader.return_label().is_none());
    let last = page(&reader);
    assert!(last > 0, "holding stays");

    // Jump again, then page back by hand to where the jump started.
    drive(&mut reader, &mut e, Event::GoToLocation(Location::Exact(0)));
    assert_eq!(page(&reader), 0);
    assert_eq!(reader.return_label().map(String::from), Some(format!("Return to page {}", last + 1)));
    for _ in 0..last {
        drive(&mut reader, &mut e, tap(1200, 900));
    }
    assert_eq!(page(&reader), last);
    assert!(reader.return_label().is_none(), "back on the page the jump left");
}

#[test]
fn contents_lists_headings_and_returns_after_a_jump() {
    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    let mut reader = open_reader(&mut e, 1);
    sent(&e);
    drive(&mut reader, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Contents)));
    let html = sent(&e).into_iter().find_map(|ev| if let Event::OpenHtml(html, _) = ev { Some(html) } else { None }).expect("the contents open");
    for heading in ["Article 1", "Intro", "Notes", "First"] {
        assert!(html.contains(heading), "{heading} in {html}");
    }
    // Choosing "First" (the last entry) jumps there the way the contents view does.
    let href = html.rsplit("href=\"@").next().unwrap();
    let offset: usize = href[..href.find('"').unwrap()].parse().unwrap();
    drive(&mut reader, &mut e, Event::GoToLocation(Location::Exact(offset)));
    assert!(page(&reader) > 0);
    assert_eq!(reader.return_label(), Some("Return to page 1"));
}

#[test]
fn switching_to_the_other_document_can_return() {
    let long = long_article();
    let mut e = env_with(&[(1, &long), (2, "<p>Short.</p>")]);
    let mut reader = open_reader(&mut e, 1);
    // The article bar's switch passes through the reader on its way to the app.
    drive(&mut reader, &mut e, Event::ShowDocument(ArticleId(1), DocKind::Comments));
    assert_eq!(e.context.inoink.doc_return, Some((ArticleId(1), DocKind::Article)));

    // The comments would open next; here the article stands in, opened as if from them.
    e.context.inoink.doc_return = Some((ArticleId(1), DocKind::Comments));
    let mut reader = open_reader(&mut e, 1);
    assert!(e.context.inoink.doc_return.is_none(), "taken by the new reader");
    assert_eq!(reader.return_label(), Some("Return to the comments"));
    sent(&e);
    let pill = reader.return_rect().unwrap();
    drive(&mut reader, &mut e, tap_rect(pill));
    assert!(sent(&e).iter().any(|ev| matches!(ev, Event::ShowDocument(ArticleId(1), DocKind::Comments))));
    assert!(e.context.inoink.doc_return.is_none(), "going back is not a new jump");

    // A pending return belongs to its article only.
    e.context.inoink.doc_return = Some((ArticleId(1), DocKind::Comments));
    let other = open_reader(&mut e, 2);
    assert!(other.return_label().is_none());
    assert!(e.context.inoink.doc_return.is_none());
}

fn linked_article(href: &str, target: &str) -> String {
    let mut s = format!("<p><a href=\"#{href}\">Follow this link to the far end of the text</a></p>");
    for i in 0..80 {
        s += &format!("<p>Paragraph {i} has enough words in it to fill the page and push the target far away.</p>");
    }
    s += &format!("<p id=\"{target}\">The far end.</p>");
    s
}

/// Taps down the left side of the first page until a link is followed (a miss pages back, which
/// does nothing on the first page).
fn tap_first_link(reader: &mut Reader, e: &mut Env) {
    for y in (250..700).step_by(8) {
        drive(reader, e, tap(200, y));
        if page(reader) > 0 {
            return;
        }
        for evt in sent(e) {
            if let Event::GoTo(_) = evt {
                drive(reader, e, evt);
                return;
            }
        }
    }
    panic!("no link found");
}

#[test]
fn tapping_a_link_offers_return_but_skipping_a_thread_does_not() {
    let a = linked_article("note-1", "note-1");
    let b = linked_article("inoink-t2", "inoink-t2");
    let mut e = env_with(&[(1, &a), (2, &b)]);

    let mut reader = open_reader(&mut e, 1);
    tap_first_link(&mut reader, &mut e);
    assert!(page(&reader) > 0);
    assert_eq!(reader.return_label(), Some("Return to page 1"));

    let mut reader = open_reader(&mut e, 2);
    tap_first_link(&mut reader, &mut e);
    assert!(page(&reader) > 0);
    assert!(reader.return_label().is_none(), "Skip reads on");
}

// ---- linked pages --------------------------------------------------------------------------

#[test]
fn link_menu_entries_keep_the_requested_url() {
    use plato_core::view::inoink::actions::link_menu_entries;
    use plato_core::view::EntryKind;
    let url = "https://linked.example/path?q=1#part";
    let entries = link_menu_entries(url, true);
    assert!(matches!(&entries[0], EntryKind::Message(host, None) if host == "linked.example"));
    let expected = [
        ("Open in reading view", InoInkEntry::OpenLink(url.into())),
        ("Show QR code", InoInkEntry::ShowQr(url.into())),
        ("Send to Karakeep", InoInkEntry::ShareLink(url.into(), String::new())),
        ("Save page to Read later", InoInkEntry::SaveWebPage(url.into())),
        ("Subscribe to feed", InoInkEntry::SubscribeUrl(url.into())),
    ];
    assert_eq!(entries.len(), expected.len() + 1);
    for (entry, (label, action)) in entries[1..].iter().zip(&expected) {
        assert!(matches!(entry, EntryKind::Command(text, EntryId::InoInk(id)) if text == label && id == action));
    }
    let more = link_menu_entries(url, false);
    assert_eq!(more.len(), expected.len());
    for (entry, (label, action)) in more[1..].iter().zip(&expected[1..]) {
        assert!(matches!(entry, EntryKind::Command(text, EntryId::InoInk(id)) if text == label && id == action));
    }
}

fn link_menu(reader: &dyn View) -> Option<&plato_core::view::menu::Menu> {
    use plato_core::view::common::locate_by_id;
    use plato_core::view::ViewId;
    locate_by_id(reader, ViewId::LinkMenu).and_then(|i| reader.child(i).downcast_ref())
}

fn choose_link_action(reader: &mut dyn View, e: &mut Env, index: usize, command_count: usize) {
    use plato_core::view::menu_entry::MenuEntry;
    let menu = link_menu(reader).expect("link menu opened");
    let entries: Vec<_> = menu.children().iter().filter_map(|v| v.downcast_ref::<MenuEntry>()).collect();
    assert_eq!(entries.len(), command_count, "all link commands fit");
    let rect = *entries[index].rect();
    drive(reader, e, tap_rect(rect));
}

fn hold_external_link(reader: &mut Reader, e: &mut Env) {
    use plato_core::view::common::locate_by_id;
    use plato_core::view::ViewId;

    let area = *reader.rect();
    let bottom = footer_slots(reader).back.min.y;
    // Use a probe grid finer than the hit-test tolerance at both test and e-reader DPI.
    for y in (area.min.y..bottom).step_by(16) {
        for x in (area.min.x..area.max.x).step_by(16) {
            drive(reader, e, Event::Gesture(GestureEvent::HoldFingerShort(Point::new(x, y), 0)));
            if link_menu(reader).is_some() {
                return;
            }
            // A miss can open the selection menu, which would consume subsequent probes.
            // Mirror the app's generic Close handler for the selection overlays.
            for id in [ViewId::SelectionMenu, ViewId::AnnotationMenu] {
                if let Some(index) = locate_by_id(reader, id) {
                    drive(reader, e, Event::Close(id));
                    reader.children_mut().remove(index);
                }
            }
        }
    }
    panic!("external link not found");
}

#[test]
fn held_links_and_web_more_queue_their_own_urls_offline() {
    use plato_core::view::ViewId;
    let url = "https://linked.example/page?source=test";
    for web in [false, true] {
        for (index, kind, key) in [(4, "save_web_page", "url"), (5, "quickadd", "feed")] {
            let html = format!("<p><a href=\"{url}\">Follow this external link to another site</a></p>");
            let mut e = env_with(&[(1, &html)]);
            let mut reader = if web {
                let path = e.context.inoink.data_dir.join("web.html");
                std::fs::write(&path, "<html><head><link rel=\"canonical\" href=\"https://elsewhere.example/\"></head><body>Page</body></html>").unwrap();
                let mut r = Reader::new_web(e.context.fb.rect(), &path, url, &e.tx, &mut e.context).expect("web reader");
                drive(&mut r, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
                let anchor = Rectangle::new(Point::new(600, 200), Point::new(620, 220));
                drive(&mut r, &mut e, Event::ToggleNear(ViewId::LinkMenu, anchor));
                r
            } else {
                let OpenResult::Ready(article) = open_article(&mut e.context, ArticleId(1)) else { panic!("cached article") };
                assert!(std::fs::read_to_string(&article.path).unwrap().contains(url), "the cached fixture keeps its external link");
                let mut r = Reader::new_article(e.context.fb.rect(), &article, &e.tx, &mut e.context).unwrap();
                drive(&mut r, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
                hold_external_link(&mut r, &mut e);
                r
            };
            choose_link_action(&mut reader, &mut e, index - usize::from(web), 6);
            let ops = e.context.inoink.store().unwrap().org_ops().unwrap();
            assert_eq!(ops.len(), 1, "{ops:?}");
            assert_eq!(ops[0].kind, kind);
            assert_eq!(ops[0].state, "pending");
            let payload: serde_json::Value = serde_json::from_str(&ops[0].payload).unwrap();
            assert_eq!(payload[key], url);
        }
    }
}

const REQUESTED: &str = "https://linked.example/request?source=test#section";

fn public_page_fixture(url: &str, body: &str) -> PageDocument {
    PageDocument {
        requested_url: url.into(),
        final_url: "https://redirect.example/resolved".into(),
        title: "Reading view".into(),
        html: format!("<html><body>{body}</body></html>"),
        assets: Arc::default(),
        missing_images: 0,
    }
}

fn enable_public_pages(e: &mut Env) {
    // UI tests drive delivery explicitly. The real worker, if scheduled, uses only this fake.
    e.context.online = true;
    e.context.inoink.sync_enabled = true;
    e.context.inoink.page_loader = Some(PageLoader::start(Arc::new(NoNet), PageOptions::default(), Arc::new(|_| {})));
}

fn begin(e: &mut Env, url: &str) -> PageView {
    let rect = e.context.fb.rect();
    begin_page(&mut e.context, rect, url, &e.tx, &mut RenderQueue::new())
}

fn deliver(e: &mut Env, view: &mut dyn View, event: PageEvent) -> Option<Reader> {
    apply_page_event(view, &event, &e.tx, &mut RenderQueue::new(), &mut e.context)
}

fn page_error_button(frame: &PageView, qr: bool) -> &Button {
    let center = footer_slots(frame).center;
    let fraction = if qr { 3 } else { 1 };
    button_at(frame, Point::new(center.min.x + fraction * center.width() as i32 / 4, center.center().y))
}

fn page_more(frame: &PageView) -> Rectangle {
    use plato_core::view::inoink::article_bar::ArticleBar;
    let bar = frame.children().iter().find_map(|c| c.downcast_ref::<ArticleBar>()).expect("top bar");
    *bar.children().iter().max_by_key(|c| c.rect().min.x).expect("More").rect()
}

#[test]
fn online_signed_out_and_explicitly_offline_modes() {
    use std::time::Duration;
    struct ObservedFetch(mpsc::Sender<()>);
    impl Fetcher for ObservedFetch {
        fn get(&self, _url: &url::Url, _max_bytes: usize) -> inoink::Result<Fetched> {
            self.0.send(()).unwrap();
            Ok(Fetched { status: 404, ..Default::default() })
        }
    }

    let mut e = env_with(&[]);
    let (observed, requests) = mpsc::channel();
    e.context.inoink.page_loader = Some(PageLoader::start(Arc::new(ObservedFetch(observed)), PageOptions::default(), Arc::new(|_| {})));
    for (enabled, sandbox, online) in [(false, false, true), (true, true, true), (true, false, false)] {
        e.context.inoink.sync_enabled = enabled;
        e.context.inoink.sandbox = sandbox;
        e.context.online = online;
        let mut frame = begin(&mut e, REQUESTED);
        assert_eq!(frame.state(), &PageState::Failed(PageFailure::Offline));
        let retry = *page_error_button(&frame, false).rect();
        drive(&mut frame, &mut e, tap_rect(retry));
        assert_eq!(frame.state(), &PageState::Failed(PageFailure::Offline));
        assert_eq!(frame.request_id(), None);
    }
    assert!(requests.try_recv().is_err());
    assert!(e.context.inoink.handle.is_none());
    e.context.online = true;
    let frame = begin(&mut e, REQUESTED);
    assert!(frame.request_id().is_some());
    requests.recv_timeout(Duration::from_secs(5)).expect("signed-out public request");
}

#[test]
fn same_url_retry_and_qr_handoff_reject_stale_events() {
    use plato_core::view::common::locate_by_id;
    use plato_core::view::ViewId;
    let mut e = env_with(&[]);
    enable_public_pages(&mut e);
    let mut frame = begin(&mut e, REQUESTED);
    let frame_id = frame.id();
    let first = frame.request_id().unwrap();
    let page = Arc::new(public_page_fixture(REQUESTED, "<p>Some readable content.</p>"));
    deliver(&mut e, &mut frame, PageEvent::Progress(first, PageStage::Extracting));
    assert_eq!(frame.state(), &PageState::Loading(PageStage::Extracting));

    // While loading, QR is offered in More. Its action cancels synchronously.
    let more = page_more(&frame);
    drive(&mut frame, &mut e, tap_rect(more));
    choose_link_action(&mut frame, &mut e, 1, 5);
    assert!(locate_by_id(&frame, ViewId::QrView).is_some());
    assert_eq!(frame.state(), &PageState::Failed(PageFailure::Cancelled));
    assert!(deliver(&mut e, &mut frame, PageEvent::Ready(first, page.clone())).is_none());
    // The QR overlay consumes the same physical tap instead of popping the frame.
    let back = footer_slots(&frame).back;
    assert!(queued_tap(&mut frame, back, &mut e).is_empty());
    assert!(locate_by_id(&frame, ViewId::QrView).is_none());

    let retry = *page_error_button(&frame, false).rect();
    drive(&mut frame, &mut e, tap_rect(retry));
    let second = frame.request_id().unwrap();
    assert_ne!(second, first);
    assert_eq!(frame.id(), frame_id, "retry stays in the same frame");
    assert!(deliver(&mut e, &mut frame, PageEvent::Ready(first, page.clone())).is_none());
    assert!(deliver(&mut e, &mut frame, PageEvent::Cancelled(first)).is_none());
    assert_eq!(frame.state(), &PageState::Loading(PageStage::Connecting));
    let reader = deliver(&mut e, &mut frame, PageEvent::Ready(second, page.clone())).expect("retry opens");
    assert_eq!(reader.web_content_bytes(), Some(page.html.len()));
}

#[test]
fn loading_cancel_pops_only_the_frame_and_cannot_reopen() {
    let article = format!("<p>{}</p>", "The original article remains open. ".repeat(800));
    let mut e = env_with(&[(1, &article)]);
    let mut source = open_reader(&mut e, 1);
    drive(&mut source, &mut e, Event::Page(plato_core::geom::CycleDir::Next));
    let source_location = source.location();
    assert!(source_location > 0);
    enable_public_pages(&mut e);

    let mut frame = begin(&mut e, REQUESTED);
    let request = frame.request_id().unwrap();
    let bar = frame.children().iter().find_map(|c| c.downcast_ref::<plato_core::view::inoink::article_bar::ArticleBar>()).unwrap();
    let title = *bar.children().iter().find_map(|c| c.downcast_ref::<plato_core::view::label::Label>()).unwrap().rect();
    let old_back = Rectangle::new(bar.rect().min, bar.rect().min + bar.rect().height() as i32);
    assert!(queued_tap(&mut frame, old_back, &mut e).is_empty());
    assert!(queued_tap(&mut frame, title, &mut e).is_empty());
    assert_eq!(frame.request_id(), Some(request));
    let back = footer_slots(&frame).back;
    assert!(matches!(queued_tap(&mut frame, back, &mut e).as_slice(), [Event::Back]));
    assert_eq!(frame.state(), &PageState::Failed(PageFailure::Cancelled));
    assert_eq!(frame.request_id(), None, "request is invalidated before adapter pops the frame");
    let ready = PageEvent::Ready(request, Arc::new(public_page_fixture(REQUESTED, "<p>Late reply.</p>")));
    assert!(deliver(&mut e, &mut frame, ready.clone()).is_none());
    assert!(deliver(&mut e, &mut source, ready).is_none());
    assert_eq!(source.location(), source_location);
    assert!(e.context.inoink.store().unwrap().is_leased(ArticleId(1)).unwrap());
}

#[test]
fn account_and_lifecycle_changes_reject_already_queued_ready() {
    use inoink::runtime::Lifecycle;
    let mut e = env_with(&[]);
    enable_public_pages(&mut e);
    for lifecycle in [Some(Lifecycle::Suspend), Some(Lifecycle::NetworkDown), Some(Lifecycle::UsbShare), None] {
        let loader = e.context.inoink.page_loader.as_ref().unwrap() as *const PageLoader;
        let mut frame = begin(&mut e, REQUESTED);
        let ready = PageEvent::Ready(frame.request_id().unwrap(), Arc::new(public_page_fixture(REQUESTED, "<p>No longer active.</p>")));
        match lifecycle {
            Some(lifecycle) => e.context.inoink.lifecycle(lifecycle),
            None => e.context.inoink.reload_accounts(true).unwrap(), // temporary, signed-out test directory
        }
        assert_eq!(loader, e.context.inoink.page_loader.as_ref().unwrap() as *const PageLoader);
        assert!(deliver(&mut e, &mut frame, ready).is_none());
        assert_eq!(frame.state(), &PageState::Failed(PageFailure::Cancelled));
    }
}

#[test]
fn render_failure_leaves_retry_and_invalid_urls_disable_qr() {
    let mut e = env_with(&[]);
    enable_public_pages(&mut e);
    let mut frame = begin(&mut e, REQUESTED);
    let id = frame.request_id().unwrap();
    assert!(deliver(&mut e, &mut frame, PageEvent::Ready(id, Arc::new(public_page_fixture(REQUESTED, "")))).is_none());
    assert_eq!(frame.state(), &PageState::Failed(PageFailure::RenderFailed));
    let back = footer_slots(&frame).back;
    assert!(matches!(queued_tap(&mut frame, back, &mut e).as_slice(), [Event::Back]));

    e.context.online = false;
    for (url, disabled) in [("not a URL", true), ("https://user@example.org/", true), ("http://127.0.0.1/local#here", false)] {
        let mut frame = begin(&mut e, url);
        let qr = page_error_button(&frame, true);
        assert_eq!(qr.disabled, disabled);
        let rect = *qr.rect();
        drive(&mut frame, &mut e, tap_rect(rect));
        assert_eq!(plato_core::view::common::locate_by_id(&frame, plato_core::view::ViewId::QrView).is_none(), disabled);
    }
}

#[test]
fn web_overlays_keep_precedence_across_state_changes_and_resize() {
    use plato_core::view::common::locate_by_id;
    use plato_core::view::ViewId;

    let mut e = env_with(&[]);
    enable_public_pages(&mut e);
    let portrait = e.context.fb.rect();
    let landscape = Rectangle::new(portrait.min, Point::new(portrait.max.y, portrait.max.x));
    let mut frame = begin(&mut e, REQUESTED);
    let request = frame.request_id().unwrap();
    let back = footer_slots(&frame).back;
    assert_eq!(*button_at(&frame, back.center()).rect(), back);
    let more = page_more(&frame);
    drive(&mut frame, &mut e, tap_rect(more));
    let menu_id = link_menu(&frame).unwrap().id();
    deliver(&mut e, &mut frame, PageEvent::Failed(request, PageFailure::NotReadable));
    assert_eq!(link_menu(&frame).unwrap().id(), menu_id, "rebuilding the base preserves the menu");
    assert_eq!(*button_at(&frame, back.center()).rect(), back, "same Back when loading or failed");

    e.context.display.dims = (landscape.width(), landscape.height());
    frame.resize(landscape, &e.tx, &mut RenderQueue::new(), &mut e.context);
    assert!(landscape.contains(link_menu(&frame).unwrap().rect()));
    let back = footer_slots(&frame).back;
    assert!(queued_tap(&mut frame, back, &mut e).is_empty(), "the first tap only dismisses More");
    assert!(link_menu(&frame).is_none());
    assert!(matches!(queued_tap(&mut frame, back, &mut e).as_slice(), [Event::Back]));
    let qr = *page_error_button(&frame, true).rect();
    drive(&mut frame, &mut e, tap_rect(qr));
    let qr_id = frame.child(locate_by_id(&frame, ViewId::QrView).unwrap()).id();
    e.context.display.dims = (portrait.width(), portrait.height());
    frame.resize(portrait, &e.tx, &mut RenderQueue::new(), &mut e.context);
    let qr = frame.child(locate_by_id(&frame, ViewId::QrView).unwrap());
    assert_eq!(qr.id(), qr_id);
    assert_eq!(*qr.rect(), portrait);
    let back = footer_slots(&frame).back;
    assert!(queued_tap(&mut frame, back, &mut e).is_empty());
    assert!(locate_by_id(&frame, ViewId::QrView).is_none());
}

#[test]
fn loading_and_failed_more_queue_the_requested_url() {
    let url = "https://linked.example/request?source=test";
    for online in [false, true] {
        for (index, kind, key) in [(3, "save_web_page", "url"), (4, "quickadd", "feed")] {
            let mut e = env_with(&[]);
            if online {
                enable_public_pages(&mut e);
            }
            let mut frame = begin(&mut e, url);
            let more = page_more(&frame);
            drive(&mut frame, &mut e, tap_rect(more));
            choose_link_action(&mut frame, &mut e, index, 5);
            let ops = e.context.inoink.store().unwrap().org_ops().unwrap();
            assert_eq!(ops.len(), 1);
            assert_eq!(ops[0].kind, kind);
            assert_eq!(ops[0].state, "pending");
            let payload: serde_json::Value = serde_json::from_str(&ops[0].payload).unwrap();
            assert_eq!(payload[key], url);
        }
    }
}

#[test]
fn web_history_keeps_article_and_web_offsets_and_prunes_count_or_bytes() {
    let long_body = "<p>A long article with many pages of ordinary text for navigation.</p>".repeat(200);
    let mut e = env_with(&[(1, &long_body)]);
    let mut source = open_reader(&mut e, 1);
    drive(&mut source, &mut e, Event::Page(plato_core::geom::CycleDir::Next));
    let source_location = source.location();
    let position = |e: &Env| e.context.inoink.store().unwrap().position(ArticleId(1)).unwrap().map(|p| p.offset);
    let saved = position(&e);

    enable_public_pages(&mut e);
    let mut frame_a = begin(&mut e, REQUESTED);
    let id = frame_a.request_id().unwrap();
    let page_a = public_page_fixture(REQUESTED, &long_body);
    let ready_a = PageEvent::Ready(id, Arc::new(page_a.clone()));
    let mut a = deliver(&mut e, &mut frame_a, ready_a.clone()).unwrap();
    drive(&mut a, &mut e, Event::Page(plato_core::geom::CycleDir::Next));
    let web_location = a.location();
    assert!(web_location > 0);

    let url_b = "https://linked.example/second";
    let mut frame_b = begin(&mut e, url_b);
    assert!(deliver(&mut e, &mut frame_b, ready_a.clone()).is_none());
    let id = frame_b.request_id().unwrap();
    let mut page_b = public_page_fixture(url_b, "<p>Another web page.</p>");
    page_b.missing_images = 1;
    let mut b = deliver(&mut e, &mut frame_b, PageEvent::Ready(id, Arc::new(page_b))).unwrap();
    assert!(plato_core::view::common::locate::<plato_core::view::notification::Notification>(&b).is_some());
    let mut history: Vec<Box<dyn View>> = vec![Box::new(source), Box::new(a)];
    assert!(web_history_prune_indices(&history.iter().map(|v| v.as_ref()).collect::<Vec<_>>(), &b).is_empty());
    drive(&mut b, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
    let back = footer_slots(&b).back;
    assert!(matches!(queued_tap(&mut b, back, &mut e).as_slice(), [Event::Back]));
    let mut a = history.pop().unwrap();
    drive(a.as_mut(), &mut e, Event::Reseed);
    assert!(deliver(&mut e, a.as_mut(), ready_a).is_none());
    assert_eq!(a.downcast_ref::<Reader>().unwrap().location(), web_location);
    drive(a.as_mut(), &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
    let back = footer_slots(a.as_ref()).back;
    assert!(matches!(queued_tap(a.as_mut(), back, &mut e).as_slice(), [Event::Back]));
    let mut source = history.pop().unwrap();
    drive(source.as_mut(), &mut e, Event::Reseed);
    assert_eq!(source.downcast_ref::<Reader>().unwrap().location(), source_location);
    assert_eq!(position(&e), saved, "web reads only have ephemeral positions");

    let rect = e.context.fb.rect();
    let extra = Reader::new_web_content(rect, &page_a, &e.tx, &mut e.context).unwrap();
    assert_eq!(web_history_prune_indices(&[source.as_ref(), a.as_ref(), &frame_a, &extra, &extra, &extra], &b), vec![1]);
    assert!(web_history_prune_indices(&[source.as_ref(), &frame_a, &extra, &extra, &extra], &b).is_empty());
    let mut large = public_page_fixture(REQUESTED, "<p>Bounded source bytes.</p>");
    large.assets = Arc::new([("assets/unused.png".to_string(), vec![0; 8 * 1024 * 1024])].into());
    let large = Reader::new_web_content(rect, &large, &e.tx, &mut e.context).unwrap();
    assert!(large.web_content_bytes().unwrap() > 8 * 1024 * 1024);
    assert!(web_history_prune_indices(&[source.as_ref(), &large, &frame_a, &large], &large).is_empty());
    assert_eq!(web_history_prune_indices(&[source.as_ref(), &large, &frame_a, &large, &large], &large), vec![1]);
}

#[test]
fn navigation_reader_image_and_home_shots() {
    use plato_core::color::BLACK;
    use plato_core::device::Device;
    use plato_core::geom::CycleDir;
    use plato_core::settings::QueueTitles;
    use plato_core::view::inoink::actions::SelectPreset;
    use plato_core::view::inoink::home::InoInkHome;
    use plato_core::view::inoink::state::ReadingQueue;

    let Some(root) = std::env::var_os("INOINK_NAV_SHOTS").map(std::path::PathBuf::from) else { return };
    let long = long_article();
    let mut e = env_with(&[(1, &long), (2, &long), (3, &long)]);
    let store = e.context.inoink.store_mut().unwrap();
    store.insert_discussion(ArticleId(1), "hn", "1", "https://news.ycombinator.com/item?id=1", "https://x.example/1").unwrap();
    store.set_discussion_comments(ArticleId(1), 3, 1794003600, 0).unwrap();
    for (id, title) in [
        (2, "Earlier observations and additional field notes from a long expedition along the northern ridge"),
        (3, "Later observations and an extensive list of further questions about the surrounding landscape"),
    ] {
        let mut neighbor = rec(id, &long);
        neighbor.title = title.into();
        store.upsert_article(&neighbor, 0).unwrap();
    }
    for id in 4..=24 {
        let mut item = rec(id, "<p>Field notes from the trail.</p>");
        item.title = format!("Field report {id}: Notes from a walk along the northern ridge");
        store.upsert_article(&item, 0).unwrap();
    }
    let queue = ReadingQueue {
        ids: vec![ArticleId(2), ArticleId(1), ArticleId(3)], read_later: false,
        label: "A deliberately long name for a collection of saved field notes and other readings from outdoors".into(),
    };
    e.context.settings.inoink.queue_titles = QueueTitles::Always;
    let path = image(&e);
    for model in ["monza", "spaBW"] {
        let device = Device::new(model, "");
        let portrait = device.dims;
        let samples = device.color_samples();
        let dir = root.join(model);
        std::fs::create_dir_all(&dir).unwrap();
        for (rotation, (width, height)) in [(0, portrait), (1, (portrait.1, portrait.0))] {
            let mut fb = Pixmap::new(width, height, samples);
            e.context.fb = Box::new(Pixmap::new(width, height, samples));
            e.context.display.dims = (width, height);
            e.context.display.rotation = rotation;
            let mut capture = |view: &dyn View, name: &str, e: &mut Env| {
                fb.clear(BLACK);
                render_full(view, &mut fb, &mut e.context.fonts);
                fb.save(dir.join(format!("{name}-rotation-{rotation}.png")).to_str().unwrap()).unwrap();
            };
            e.context.inoink.queue = Some(queue.clone());
            let mut reader = open_reader(&mut e, 1);
            drive(&mut reader, &mut e, Event::Page(CycleDir::Next));
            assert!(!has_upper_bar(&reader));
            capture(&reader, "article-hidden-upper-bar", &mut e);
            let center = reader.rect().center();
            drive(&mut reader, &mut e, tap(center.x, center.y));
            assert!(has_upper_bar(&reader));
            capture(&reader, "article-upper-bar", &mut e);

            e.context.inoink.queue = Some(ReadingQueue {
                ids: vec![ArticleId(1)], read_later: false, label: "Queue".into(),
            });
            let single = open_reader(&mut e, 1);
            capture(&single, "article-single-in-queue", &mut e);
            e.context.inoink.queue = Some(queue.clone());

            let mut comments = open_comments_fixture(&mut e);
            drive(&mut comments, &mut e, Event::Page(CycleDir::Next));
            assert!(!has_upper_bar(&comments));
            capture(&comments, "comments-hidden-upper-bar", &mut e);
            drive(&mut comments, &mut e, Event::Toggle(plato_core::view::ViewId::TopBottomBars));
            assert!(has_upper_bar(&comments));
            capture(&comments, "comments-upper-bar", &mut e);

            e.context.inoink.image_zoom.remove(&path);
            let mut viewer = ImageView::new(e.context.fb.rect(), path.clone(), &mut e.context);
            capture(&viewer, "image-fit", &mut e);
            let plus = *zoom_button(&viewer, ZoomStep::In).rect();
            drive(&mut viewer, &mut e, tap_rect(plus));
            capture(&viewer, "image-zoomed", &mut e);

            e.context.inoink.collection = e.context.inoink.tab.root();
            e.context.inoink.show_categories = false;
            let mut home = InoInkHome::new(e.context.fb.rect(), &e.tx, &mut RenderQueue::new(), &mut e.context);
            assert!(!home.visible_articles().is_empty());
            capture(&home, "home-root", &mut e);
            let feed = Collection::Feed(StreamId::new("feed/https://x.example/rss"));
            drive(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::OpenCategory(feed.clone()))));
            assert_eq!(e.context.inoink.collection, feed);
            drive(&mut home, &mut e, Event::Page(CycleDir::Next));
            capture(&home, "home-filtered", &mut e);
            drive(&mut home, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::Select(SelectPreset::Page))));
            capture(&home, "home-selection", &mut e);
        }
    }
}

#[test]
fn web_frames_repaint_at_portrait_and_landscape_sizes() {
    use plato_core::color::{BLACK, WHITE};
    use plato_core::view::common::locate_by_id;
    use plato_core::view::ViewId;

    let mut shots: Vec<_> = ["INOINK_WEB_SHOTS", "INOINK_NAV_SHOTS"].into_iter()
        .filter_map(std::env::var_os).map(std::path::PathBuf::from).collect();
    shots.sort();
    shots.dedup();
    let mut e = env_with(&[]);
    enable_public_pages(&mut e);
    let img = std::fs::read(image(&e)).unwrap();
    for (model, portrait) in [("monza", (1264, 1680)), ("spaBW", (1072, 1448))] {
        let dirs: Vec<_> = shots.iter().map(|root| root.join(model)).collect();
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
        }
        let samples = plato_core::device::Device::new(model, "").color_samples();
        for (rotation, (width, height)) in [(0, portrait), (1, (portrait.1, portrait.0))] {
            let mut fb = Pixmap::new(width, height, samples);
            e.context.fb = Box::new(Pixmap::new(width, height, samples));
            e.context.display.dims = (width, height);
            e.context.display.rotation = rotation;
            let mut render = |view: &dyn View, name: &str, e: &mut Env| {
                fb.clear(BLACK);
                render_full(view, &mut fb, &mut e.context.fonts);
                for dir in &dirs {
                    fb.save(dir.join(format!("web-{name}-rotation-{rotation}.png")).to_str().unwrap()).unwrap();
                }
            };

            let mut loading = begin(&mut e, REQUESTED);
            let id = loading.request_id().unwrap();
            deliver(&mut e, &mut loading, PageEvent::Progress(id, PageStage::Images { done: 1, total: 3 }));
            render(&loading, "loading", &mut e);
            assert!(loading.is_background());
            for (name, reason) in [
                ("offline", PageFailure::Offline),
                ("cancelled", PageFailure::Cancelled),
                ("timeout", PageFailure::Timeout),
                ("blocked", PageFailure::BlockedAddress),
                ("https", PageFailure::HttpsRequired),
                ("refused", PageFailure::Refused),
                ("non-html", PageFailure::UnsupportedContent),
                ("too-large", PageFailure::TooLarge),
                ("not-readable", PageFailure::NotReadable),
                ("render-failed", PageFailure::RenderFailed),
                ("other", PageFailure::Other),
            ] {
                let mut failed = begin(&mut e, REQUESTED);
                let id = failed.request_id().unwrap();
                deliver(&mut e, &mut failed, PageEvent::Failed(id, reason));
                render(&failed, name, &mut e);
                let back = footer_slots(&failed).back;
                assert_eq!(*button_at(&failed, back.center()).rect(), back);
                let retry = *page_error_button(&failed, false).rect();
                let qr = *page_error_button(&failed, true).rect();
                let band = footer_rect(*failed.rect(), CURRENT_DEVICE.dpi);
                assert!(band.contains(&back) && band.contains(&retry) && band.contains(&qr));
                assert_eq!(back.max.x, retry.min.x);
                assert_eq!(retry.max.x, qr.min.x);
                assert_eq!(qr.max.x, band.max.x);
                assert!(retry.width().abs_diff(qr.width()) <= 1);
                if reason == PageFailure::NotReadable {
                    let button = qr;
                    drive(&mut failed, &mut e, tap_rect(button));
                    assert!(locate_by_id(&failed, ViewId::QrView).is_some());
                    render(&failed, "qr", &mut e);
                }
            }
            render(&loading, "loading", &mut e);
            assert_eq!(fb.get_pixel(10, height / 3).rgb(), WHITE.rgb(), "clear old reader and toast pixels");
            let rect = footer_slots(&loading).back;
            assert!((rect.min.y..rect.max.y).any(|y| (rect.min.x..rect.max.x).any(|x| {
                fb.get_pixel(x as u32, y as u32).rgb() != WHITE.rgb()
            })), "loading Back should paint");

            if !dirs.is_empty() {
                let mut doc = public_page_fixture(REQUESTED, "<h1>Field notes</h1><p>A public linked page with preserved structure.</p><figure><img src=\"assets/photo.png\"/><figcaption>A caption under the photo.</figcaption></figure><ul><li>One list item</li><li>A second item</li></ul><table><caption>Observations</caption><tr><th>Site</th><th>Species</th></tr><tr><td>North ridge</td><td>Grand fir</td></tr></table>");
                doc.assets = Arc::new([("assets/photo.png".to_string(), img.clone())].into());
                let mut reader = deliver(&mut e, &mut loading, PageEvent::Ready(id, Arc::new(doc))).unwrap();
                fb.clear(BLACK);
                render_full(&reader, &mut fb, &mut e.context.fonts);
                for dir in &dirs {
                    fb.save(dir.join(format!("web-content-rotation-{rotation}.png")).to_str().unwrap()).unwrap();
                }
                let rect = footer_slots(&reader).center;
                assert!(!has_upper_bar(&reader));
                drive(&mut reader, &mut e, tap(rect.center().x, rect.min.y / 2));
                assert!(has_upper_bar(&reader));
                fb.clear(BLACK);
                render_full(&reader, &mut fb, &mut e.context.fonts);
                for dir in &dirs {
                    fb.save(dir.join(format!("web-content-upper-bar-rotation-{rotation}.png")).to_str().unwrap()).unwrap();
                }
            }
        }
    }
}

#[test]
fn management_reports_queued_not_server_success() {
    use plato_core::view::inoink::manage::apply;
    let mut e = env_with(&[]);
    let url = "https://linked.example/page";
    assert_eq!(apply(&mut e.context, &InoInkEntry::SaveWebPage(url.into()), None).unwrap().as_deref(),
        Some("Page queued for Read later. It will be saved when connected."));
    assert_eq!(apply(&mut e.context, &InoInkEntry::Subscribe, Some(url)).unwrap().as_deref(),
        Some("Feed subscription queued. It appears after a successful sync."));
}

#[test]
fn web_page_feedback_reports_only_the_first_failure() {
    use plato_core::view::inoink::actions::web_page_message;
    let mut report = inoink::sync::CycleReport::default();
    assert_eq!(web_page_message(&report), None);
    report.web_page_errors = vec!["first".into(), "second".into()];
    assert_eq!(web_page_message(&report).as_deref(), Some("first"));
}

// ---- highlight styles ----------------------------------------------------------------------

use inoink::highlight::{ExportFormat, HighlightColor, HighlightStyle};
use plato_core::document::TextLocation;
use plato_core::view::inoink::highlight_mark::{self, Mark};

fn blank() -> Pixmap {
    let mut p = Pixmap::new(200, 100, 3);
    p.clear(plato_core::color::WHITE);
    p
}

fn mark(style: HighlightStyle, color: HighlightColor) -> Mark {
    Mark { style, color, noted: false }
}

#[test]
fn shading_tints_on_colour_screens_and_grays_elsewhere() {
    let word = [Rectangle::new(Point::new(10, 10), Point::new(60, 40))];
    let clip = Rectangle::new(Point::new(0, 0), Point::new(200, 100));
    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Shaded, HighlightColor::Blue), true, &blank(), Point::new(0, 0));
    assert_eq!(p.get_pixel(20, 20).rgb(), HighlightColor::Blue.tint());
    assert_eq!(p.get_pixel(100, 20).rgb(), [255, 255, 255], "outside the words");

    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Shaded, HighlightColor::Blue), false, &blank(), Point::new(0, 0));
    assert_eq!(p.get_pixel(20, 20).rgb(), [0xDD; 3], "grayscale: the usual gray");
    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, Mark { noted: true, ..mark(HighlightStyle::Shaded, HighlightColor::Gray) }, false, &blank(), Point::new(0, 0));
    assert_eq!(p.get_pixel(20, 20).rgb(), [0xBB; 3], "a note shades darker");

    // Text under a tint stays as dark as it was.
    let mut p = blank();
    p.draw_rectangle(&Rectangle::new(Point::new(20, 20), Point::new(22, 22)), plato_core::color::BLACK);
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Shaded, HighlightColor::Yellow), true, &blank(), Point::new(0, 0));
    assert_eq!(p.get_pixel(21, 21).rgb(), [0, 0, 0]);
}

#[test]
fn underlines_are_solid_or_dotted_in_the_ink() {
    let word = [Rectangle::new(Point::new(10, 10), Point::new(100, 46))];
    let clip = Rectangle::new(Point::new(0, 0), Point::new(200, 100));
    let t = highlight_mark::line_thickness(36);
    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Underline, HighlightColor::Green), true, &blank(), Point::new(0, 0));
    assert_eq!(p.get_pixel(50, 45).rgb(), HighlightColor::Green.ink());
    assert_eq!(p.get_pixel(50, (46 - t - 1) as u32).rgb(), [255, 255, 255], "only the bottom line");
    let solid = (10..100).filter(|&x| p.get_pixel(x, 45).rgb() != [255, 255, 255]).count();
    assert_eq!(solid, 90);

    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Dotted, HighlightColor::Gray), false, &blank(), Point::new(0, 0));
    let inked = (10..100).filter(|&x| p.get_pixel(x, 45).rgb() == [0, 0, 0]).count();
    assert_eq!(t, 3);
    assert!((20..=40).contains(&inked), "dots, about a third inked: {inked}");
}

#[test]
fn underlines_skip_the_ink_of_descenders() {
    use plato_core::color::BLACK;
    let word = [Rectangle::new(Point::new(10, 10), Point::new(100, 46))];
    let clip = Rectangle::new(Point::new(0, 0), Point::new(200, 100));
    let t = highlight_mark::line_thickness(36);
    // The page as rendered, drawn 30 px further right and 5 px lower than the screen: a
    // descender crosses the line at screen x 40..44.
    let offset = Point::new(30, 5);
    let mut page = Pixmap::new(300, 200, 1);
    page.clear(plato_core::color::WHITE);
    page.draw_rectangle(&Rectangle::new(Point::new(70, 30 + 5), Point::new(74, 46 + 5)), BLACK);
    let row = |p: &Pixmap| (10..100).map(|x| p.get_pixel(x, 45).rgb() != [255, 255, 255]).collect::<Vec<bool>>();
    for style in [HighlightStyle::Underline, HighlightStyle::Dotted] {
        let mut full = blank();
        highlight_mark::draw(&mut full, &word, &clip, mark(style, HighlightColor::Gray), false, &page, offset);
        let inked = row(&full);
        // The gap: the descender widened by the thickness on each side.
        for x in (40 - t)..(44 + t) {
            assert!(!inked[(x - 10) as usize], "{style:?}: ink at {x}");
        }
        assert!(inked[..(40 - t - 10) as usize].iter().any(|v| *v), "{style:?}: the line before the gap");
        assert!(inked[(44 + t - 10) as usize..].iter().any(|v| *v), "{style:?}: the line after the gap");
        // A redraw of only part of the line breaks it in the same places.
        let mut part = blank();
        let half = Rectangle::new(Point::new(0, 0), Point::new(50, 100));
        highlight_mark::draw(&mut part, &word, &half, mark(style, HighlightColor::Gray), false, &page, offset);
        assert_eq!(row(&part)[..40], inked[..40], "{style:?}");
        assert!(row(&part)[40..].iter().all(|v| !*v), "{style:?}: nothing outside the clip");
    }
    // A page that does not cover the line has nothing to skip.
    let mut p = blank();
    highlight_mark::draw(&mut p, &word, &clip, mark(HighlightStyle::Underline, HighlightColor::Gray), false, &page, Point::new(1000, 1000));
    assert_eq!(row(&p).iter().filter(|v| **v).count(), 90);
}

fn hold_and_highlight(reader: &mut Reader, e: &mut Env, x: i32) -> usize {
    let before = e.context.inoink.store().unwrap().highlights(ArticleId(1)).unwrap().len();
    for y in (300..1500).step_by(37) {
        drive(reader, e, Event::Gesture(GestureEvent::HoldFingerShort(Point::new(x, y), 0)));
        drive(reader, e, Event::Select(EntryId::HighlightSelection));
        let now = e.context.inoink.store().unwrap().highlights(ArticleId(1)).unwrap().len();
        if now > before {
            return now;
        }
        drive(reader, e, Event::Close(plato_core::view::ViewId::AnnotationMenu));
    }
    panic!("no word found to highlight");
}

#[test]
fn highlight_style_is_saved_and_becomes_the_default() {
    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    let mut reader = open_reader(&mut e, 1);
    hold_and_highlight(&mut reader, &mut e, 300);
    let h = e.context.inoink.store().unwrap().highlights(ArticleId(1)).unwrap().remove(0);
    // Shading, gray on grayscale screens (as before styles) and yellow on colour ones.
    let colour = plato_core::device::CURRENT_DEVICE.color_samples() > 1;
    let expected = if colour { HighlightColor::Yellow } else { HighlightColor::Gray };
    assert_eq!((h.style, h.color), (HighlightStyle::Shaded, expected));

    let sel = [TextLocation::Dynamic(h.start_loc as usize), TextLocation::Dynamic(h.end_loc as usize)];
    drive(&mut reader, &mut e, Event::Select(EntryId::HighlightStyle(sel, HighlightStyle::Dotted)));
    drive(&mut reader, &mut e, Event::Select(EntryId::HighlightColor(sel, HighlightColor::Pink)));
    let h = e.context.inoink.store().unwrap().highlights(ArticleId(1)).unwrap().remove(0);
    assert_eq!((h.style, h.color), (HighlightStyle::Dotted, HighlightColor::Pink));
    assert_eq!(e.context.settings.inoink.highlight_style, HighlightStyle::Dotted);
    assert_eq!(e.context.settings.inoink.highlight_color, Some(HighlightColor::Pink));

    // The next highlight is drawn the same way, and both come back after reopening.
    hold_and_highlight(&mut reader, &mut e, 900);
    let list = e.context.inoink.store().unwrap().highlights(ArticleId(1)).unwrap();
    assert!(list.iter().all(|h| (h.style, h.color) == (HighlightStyle::Dotted, HighlightColor::Pink)), "{list:?}");
    drop(reader);
    let _ = open_reader(&mut e, 1);
}

// ---- export --------------------------------------------------------------------------------

#[test]
fn export_writes_markdown_and_html_beside_the_data() {
    let long = long_article();
    let mut e = env_with(&[(1, &long)]);
    let mut reader = open_reader(&mut e, 1);
    let exports = e.context.inoink.data_dir.parent().unwrap().join("exports");

    sent(&e);
    drive(&mut reader, &mut e, Event::Select(EntryId::InoInk(InoInkEntry::ExportHighlights(ExportFormat::Markdown))));
    assert!(!exports.exists() || std::fs::read_dir(&exports).unwrap().next().is_none(), "nothing to export yet");

    hold_and_highlight(&mut reader, &mut e, 300);
    for format in [ExportFormat::Markdown, ExportFormat::Html] {
        let msg = plato_core::view::inoink::actions::export_highlights(&e.context, format).unwrap();
        assert!(msg.starts_with("Exported 1 highlight to exports/inoink-highlights-"), "{msg}");
    }
    let mut files: Vec<String> = std::fs::read_dir(&exports).unwrap().map(|f| f.unwrap().file_name().to_string_lossy().into_owned()).collect();
    files.sort();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files[0].ends_with(".html") && files[1].ends_with(".md"), "{files:?}");
    let md = std::fs::read_to_string(exports.join(&files[1])).unwrap();
    assert!(md.starts_with("# InoInk highlights") && md.contains("## Article 1"));
    let html = std::fs::read_to_string(exports.join(&files[0])).unwrap();
    assert!(html.contains("<h2>Article 1</h2>") && html.contains("class=\"shaded\""));
}

// ---- Details -------------------------------------------------------------------------------

/// Taps the left third of `reader` below its top strip (where a miss only pages back) until a
/// feed is opened: where, and which.
fn tap_for_feed(reader: &mut Reader, e: &mut Env) -> Option<(Point, Vec<StreamId>)> {
    let area = *reader.rect();
    for y in (area.min.y + area.height() as i32 / 8..area.max.y * 2 / 3).step_by(12) {
        for x in (area.min.x..area.min.x + area.width() as i32 / 3).step_by(12) {
            drive(reader, e, tap(x, y));
            let opened: Vec<StreamId> = sent(e).into_iter().filter_map(|evt| if let Event::OpenFeed(f) = evt { Some(f) } else { None }).collect();
            if !opened.is_empty() {
                return Some((Point::new(x, y), opened));
            }
        }
    }
    None
}

#[test]
fn details_source_opens_its_feed_only_from_details() {
    let mut e = env_with(&[(1, "<p>Body</p>")]);
    let rect = e.context.fb.rect();
    let html = {
        let store = e.context.inoink.store().unwrap();
        let mut rec = store.article_record(ArticleId(1)).unwrap().unwrap();
        rec.origin_title = "X & <Co>".into();
        plato_core::view::inoink::details::details_html(store, ArticleId(1), &rec)
    };
    assert!(html.contains("<a href=\"inoink:source-feed\" style=\"text-decoration: underline\">X &amp; &lt;Co&gt;</a>"), "{html}");
    assert!(!html.contains("x.example/rss"), "the stream never goes into the page");

    let mut details = Reader::from_details(rect, ArticleId(1), &e.tx, &mut e.context).unwrap();
    drive(&mut details, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    let (at, opened) = tap_for_feed(&mut details, &mut e).expect("the source link");
    assert_eq!(opened, vec![StreamId::new("feed/https://x.example/rss")]);

    // Any other page with the same link opens nothing.
    let mut plain = Reader::from_html(rect, &html, None, &e.tx, &mut e.context);
    drive(&mut plain, &mut e, Event::Update(plato_core::framebuffer::UpdateMode::Partial));
    sent(&e);
    drive(&mut plain, &mut e, tap(at.x, at.y));
    assert!(!sent(&e).iter().any(|evt| matches!(evt, Event::OpenFeed(_))));
}

#[test]
fn details_of_an_article_without_a_feed_has_no_link() {
    let e = env_with(&[(1, "<p>Body</p>")]);
    let store = e.context.inoink.store().unwrap();
    let mut rec = store.article_record(ArticleId(1)).unwrap().unwrap();
    rec.origin_stream = "user/-/label/Saved".into();
    let html = plato_core::view::inoink::details::details_html(store, ArticleId(1), &rec);
    assert!(!html.contains("inoink:source-feed"));
    assert!(html.contains("<b>Source</b><br/>X</p>"));
}
