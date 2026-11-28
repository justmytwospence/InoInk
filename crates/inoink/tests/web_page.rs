//! The reading view of a linked page: extraction, refusal of http and non-HTML, short pages.

use inoink::content::extract::page_title;
use inoink::content::images::{Fetched, Fetcher};
use inoink::content::{prepare_article, ArticleMeta, AssetMap};
use inoink::error::Result;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use url::Url;

struct Pages(HashMap<String, Fetched>);

impl Fetcher for Pages {
    fn get(&self, url: &Url, _max: usize) -> Result<Fetched> {
        Ok(self.0.get(url.as_str()).cloned().unwrap_or(Fetched { status: 404, ..Default::default() }))
    }
}

fn html(body: &str) -> Fetched {
    Fetched { status: 200, content_type: Some("text/html; charset=utf-8".into()), location: None, body: body.as_bytes().to_vec() }
}

fn long_page() -> String {
    let para: String = (0..60).map(|i| format!("word{i} ")).collect();
    format!(
        "<html><head><title>  Plain   title </title><meta property=\"og:title\" content=\"The Real Title\"></head><body><nav>menu</nav>\
         <article><p>{para}</p><p>{para}</p><p>{para}</p></article></body></html>"
    )
}

#[test]
fn page_title_prefers_og_title() {
    assert_eq!(page_title(&long_page()).as_deref(), Some("The Real Title"));
    assert_eq!(page_title("<html><head><title>  Plain   title </title></head></html>").as_deref(), Some("Plain title"));
    assert_eq!(page_title("<html><body>nothing</body></html>"), None);
}

#[test]
fn page_title_handles_deep_markup_on_a_small_stack() {
    let nested = format!("<title> Fallback title </title><body>{}Body</body>", "<span>".repeat(2048));
    let title = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || page_title(&nested)).unwrap().join().unwrap();
    assert_eq!(title.as_deref(), Some("Fallback title"));
}

#[test]
fn independent_loader_validates_redirects_mime_and_bounds() {
    use inoink::web::{load_page, PageFailure, PageOptions};
    let mut pages = HashMap::new();
    pages.insert(
        "https://site.example/post".into(),
        Fetched { status: 302, location: Some("https://other.example/path/page".into()), ..Default::default() },
    );
    pages.insert("https://other.example/path/page".into(), html(&long_page()));
    let pages = Pages(pages);
    let cancel = AtomicBool::new(false);
    let options = PageOptions::default();
    let result = load_page(&pages, "https://site.example/post#part", &options, &cancel, &|_| {}).unwrap();
    assert_eq!(result.requested_url, "https://site.example/post#part");
    assert_eq!(result.final_url, "https://other.example/path/page");
    assert!(result.html.contains("word10"));
    assert_eq!(load_page(&pages, "http://site.example/post", &options, &cancel, &|_| {}).unwrap_err(), PageFailure::HttpsRequired);
    assert_eq!(load_page(&pages, "https://127.0.0.1/", &options, &cancel, &|_| {}).unwrap_err(), PageFailure::BlockedAddress);
    assert_eq!(load_page(&pages, "https://user:pass@site.example/", &options, &cancel, &|_| {}).unwrap_err(), PageFailure::BlockedAddress);
    let small = PageOptions { max_page_bytes: 1, ..options.clone() };
    assert_eq!(load_page(&pages, "https://site.example/post", &small, &cancel, &|_| {}).unwrap_err(), PageFailure::TooLarge);
    let no_time = PageOptions { network_timeout: std::time::Duration::ZERO, ..options };
    assert_eq!(load_page(&pages, "https://site.example/post", &no_time, &cancel, &|_| {}).unwrap_err(), PageFailure::Timeout);
}

#[test]
fn independent_loader_rejects_non_html_and_unreadable_pages() {
    use inoink::web::{load_page, PageFailure, PageOptions};
    let mut pages = HashMap::new();
    pages.insert(
        "https://site.example/file".into(),
        Fetched { status: 200, content_type: Some("text/nothtml".into()), body: long_page().into_bytes(), ..Default::default() },
    );
    pages.insert("https://site.example/short".into(), html("<article><p>short</p><img src='https://site.example/image'></article>"));
    let pages = Pages(pages);
    let cancel = AtomicBool::new(false);
    let options = PageOptions::default();
    assert_eq!(load_page(&pages, "https://site.example/file", &options, &cancel, &|_| {}).unwrap_err(), PageFailure::UnsupportedContent);
    assert_eq!(load_page(&pages, "https://site.example/short", &options, &cancel, &|_| {}).unwrap_err(), PageFailure::NotReadable);
}

#[test]
fn independent_loader_bounds_url_expansion_before_downloading_images() {
    use inoink::web::{load_page, PageFailure, PageOptions, PageStage};

    let url = format!("https://site.example/{}/page", "a".repeat(7500));
    for markup in ["<a href='x'></a>", "<img src='x'>"] {
        let body = long_page().replace("</article>", &format!("{}</article>", markup.repeat(1200)));
        let pages = Pages(HashMap::from([(url.clone(), html(&body))]));
        let result = load_page(&pages, &url, &PageOptions::default(), &AtomicBool::new(false), &|stage| {
            assert!(!matches!(stage, PageStage::Images { .. }));
        });
        assert_eq!(result.unwrap_err(), PageFailure::TooLarge);
    }
}

#[test]
fn independent_loader_rejects_excessive_parser_nesting_as_too_large() {
    use inoink::web::{load_page, PageFailure, PageOptions, PageStage};

    let url = "https://site.example/page";
    let body = long_page().replace("</article>", &format!("</article><nav>{}</nav>", "<div/>".repeat(2048)));
    let pages = Pages(HashMap::from([(url.into(), html(&body))]));
    let result = load_page(&pages, url, &PageOptions::default(), &AtomicBool::new(false), &|stage| {
        assert!(!matches!(stage, PageStage::Images { .. }));
    });
    assert_eq!(result.unwrap_err(), PageFailure::TooLarge);
}

#[test]
fn independent_loader_rejects_prose_lost_at_the_sanitizer_depth_limit() {
    use inoink::content::extract::extract_reading_page;
    use inoink::web::{load_page, PageFailure, PageOptions};

    let url = "https://site.example/page";
    let deep_prose = "Substantial readable prose in the extracted article. ".repeat(10);
    let linked = "Visible but linked text isn't article prose. ".repeat(6);
    let body = format!(
        "<title>Not a substitute for prose</title><article><p>Short intro.</p><a href='/other'>{linked}</a>{}<p>{deep_prose}</p>{}</article>",
        "<span>".repeat(50),
        "</span>".repeat(50)
    );
    assert!(extract_reading_page(&body).is_some());
    let pages = Pages(HashMap::from([(url.into(), html(&body))]));
    assert_eq!(load_page(&pages, url, &PageOptions::default(), &AtomicBool::new(false), &|_| {}).unwrap_err(), PageFailure::NotReadable);
}

#[test]
fn independent_loader_accepts_a_readable_short_semantic_list() {
    use inoink::web::{load_page, PageOptions};

    let url = "https://site.example/page";
    let body = "<article><ul><li>First substantial list item with several words.</li><li>Second substantial list item with several words.</li><li>Third substantial list item with several words.</li></ul></article>";
    let pages = Pages(HashMap::from([(url.into(), html(body))]));
    let page = load_page(&pages, url, &PageOptions::default(), &AtomicBool::new(false), &|_| {}).unwrap();
    assert!(page.html.contains("<li>Third substantial"));
}

#[test]
fn independent_loader_loads_images_against_redirect_base_and_degrades_failures() {
    use inoink::web::{load_page, PageOptions};
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let body = long_page()
        .replace("</article>", "<figure><img src='image.png' alt='A picture'><figcaption>Caption</figcaption></figure></article>");
    let mut pages = HashMap::new();
    pages.insert(
        "https://site.example/post".into(),
        Fetched { status: 302, location: Some("https://other.example/dir/page".into()), ..Default::default() },
    );
    pages.insert("https://other.example/dir/page".into(), html(&body));
    pages.insert("https://other.example/dir/image.png".into(), Fetched { status: 200, body: png.into_inner(), ..Default::default() });
    let pages = Pages(pages);
    let cancel = AtomicBool::new(false);
    let options = PageOptions::default();
    let page = load_page(&pages, "https://site.example/post", &options, &cancel, &|_| {}).unwrap();
    assert_eq!(page.assets.len(), 1);
    assert_eq!(page.missing_images, 0);
    assert!(page.html.contains("assets/"));
    let limited = PageOptions { max_assets: 0, ..options };
    let page = load_page(&pages, "https://site.example/post", &limited, &cancel, &|_| {}).unwrap();
    assert_eq!(page.missing_images, 1);
    assert!(page.html.contains("A picture"));
    assert!(!page.html.contains("inoink-retry:"));
}

#[test]
fn linked_svg_image_is_replaced_by_alt_text_even_with_raster_mime() {
    use inoink::web::{load_page, PageOptions};

    let url = "https://site.example/page";
    let body = long_page().replace("</article>", "<img src='/diagram.png' alt='A diagram'></article>");
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>"#;
    let image = Fetched { status: 200, content_type: Some("image/png".into()), body: svg.to_vec(), ..Default::default() };
    let pages = Pages(HashMap::from([(url.into(), html(&body)), ("https://site.example/diagram.png".into(), image)]));

    let page = load_page(&pages, url, &PageOptions::default(), &AtomicBool::new(false), &|_| {}).unwrap();
    assert_eq!(page.missing_images, 1);
    assert!(page.assets.is_empty());
    assert!(page.html.contains(r#"<p class="inoink-missing">A diagram</p>"#));
}

#[test]
fn linked_formulas_spend_output_budget_but_not_download_budget() {
    use inoink::web::{load_page, PageOptions};

    let url = "https://site.example/page";
    let body = long_page().replace("</article>", r"<p>Formula: \(x^2\)</p><img src='/image.png' alt='Image'></article>");
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let png = png.into_inner();
    let cap = png.len();
    let image = Fetched { status: 200, body: png, ..Default::default() };
    let pages = Pages(HashMap::from([(url.into(), html(&body)), ("https://site.example/image.png".into(), image)]));

    let options = PageOptions { max_fetched_bytes: cap, ..Default::default() };
    let page = load_page(&pages, url, &options, &AtomicBool::new(false), &|_| {}).unwrap();
    assert_eq!(page.assets.len(), 3, "image PNG, formula PNG, and formula metrics");
    assert_eq!(page.missing_images, 0);
    assert!(page.html.contains(r#"class="inoink-math""#));

    let zero_download = PageOptions { max_fetched_bytes: 0, ..options };
    let page = load_page(&pages, url, &zero_download, &AtomicBool::new(false), &|_| {}).unwrap();
    assert_eq!(page.assets.len(), 2);
    assert_eq!(page.missing_images, 1);
    let formula_bytes = page.assets.values().map(Vec::len).sum::<usize>();
    let tight_output = PageOptions { max_normalized_bytes: formula_bytes - 1, ..zero_download };
    let page = load_page(&pages, url, &tight_output, &AtomicBool::new(false), &|_| {}).unwrap();
    assert!(page.assets.is_empty());
    assert!(page.html.contains(r#"<code class="inoink-tex">x^2</code>"#));
}

#[test]
fn independent_loader_charges_only_received_image_bytes() {
    use inoink::error::Error;
    use inoink::web::{load_page, PageOptions};
    use std::sync::Mutex;
    use std::time::Duration;

    struct Images {
        calls: Mutex<Vec<(String, usize)>>,
        png: Vec<u8>,
    }

    impl Fetcher for Images {
        fn get(&self, _: &Url, _: usize) -> Result<Fetched> {
            unreachable!("the linked-page loader requests a timeout")
        }

        fn get_with_timeout_counted(&self, url: &Url, max_bytes: usize, _: Duration, received: &mut usize) -> Result<Fetched> {
            self.calls.lock().unwrap().push((url.path().to_string(), max_bytes));
            let response = match url.path() {
                "/page" => html(
                    &long_page()
                        .replace("</article>", "<img src='/offline'><img src='/redirect'><img src='/partial'><img src='/ok'></article>"),
                ),
                "/offline" => return Err(Error::Offline),
                "/redirect" => Fetched { status: 302, location: Some("/refused".into()), body: vec![0; 2], ..Default::default() },
                "/refused" => Fetched { status: 403, body: vec![0; 3], ..Default::default() },
                "/partial" => {
                    *received += 7;
                    return Err(Error::Retryable("body timed out".into()));
                }
                "/ok" => Fetched { status: 200, body: self.png.clone(), ..Default::default() },
                _ => unreachable!(),
            };
            *received += response.body.len();
            Ok(response)
        }
    }

    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let images = Images { calls: Mutex::new(Vec::new()), png: png.into_inner() };
    let cap = images.png.len() + 12;
    let options = PageOptions { max_image_bytes: cap, max_fetched_bytes: cap, ..PageOptions::default() };
    let page = load_page(&images, "https://site.example/page", &options, &AtomicBool::new(false), &|_| {}).unwrap();
    assert_eq!(page.assets.len(), 1);
    assert_eq!(page.missing_images, 3);
    assert_eq!(
        *images.calls.lock().unwrap(),
        [
            ("/page".into(), options.max_page_bytes),
            ("/offline".into(), cap),
            ("/redirect".into(), cap),
            ("/refused".into(), cap - 2),
            ("/partial".into(), cap - 5),
            ("/ok".into(), cap - 12),
        ]
    );
}

#[test]
fn independent_loader_replaces_pending_and_cancels_immediately() {
    use inoink::web::{PageEvent, PageLoader, PageOptions};
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;
    struct Blocking {
        entered: mpsc::Sender<String>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Fetcher for Blocking {
        fn get(&self, url: &Url, _: usize) -> Result<Fetched> {
            self.entered.send(url.path().to_string()).unwrap();
            if url.path() == "/a" {
                self.release.lock().unwrap().recv().unwrap();
            }
            Ok(html(&long_page()))
        }
    }
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (events_tx, events_rx) = mpsc::channel();
    let loader = PageLoader::start(
        Arc::new(Blocking { entered: entered_tx, release: Mutex::new(release_rx) }),
        PageOptions::default(),
        Arc::new(move |event| {
            events_tx.send(event).unwrap();
        }),
    );
    let a = loader.load("https://site.example/a".into());
    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "/a");
    let b = loader.load("https://site.example/b".into());
    let c = loader.load("https://site.example/c".into());
    let mut cancelled = Vec::new();
    while cancelled.len() < 2 {
        if let PageEvent::Cancelled(id) = events_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            cancelled.push(id);
        }
    }
    assert_eq!(cancelled, vec![a, b]);
    release_tx.send(()).unwrap();
    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "/c");
    loop {
        match events_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            PageEvent::Ready(id, _) => {
                assert_eq!(id, c);
                break;
            }
            PageEvent::Failed(id, why) => panic!("unexpected failure {id:?}: {why:?}"),
            _ => {}
        }
    }
}

#[test]
fn independent_loader_does_not_cancel_a_committed_completion() {
    use inoink::web::{PageEvent, PageLoader, PageOptions};
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    let pages = Pages(HashMap::from([
        ("https://site.example/a".into(), html(&long_page())),
        ("https://site.example/next".into(), html(&long_page())),
    ]));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let (events_tx, events_rx) = mpsc::channel();
    let loader = PageLoader::start(
        Arc::new(pages),
        PageOptions::default(),
        Arc::new(move |event| {
            if let PageEvent::Ready(id, page) = &event {
                if page.final_url.ends_with("/a") {
                    entered_tx.send(*id).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
            }
            events_tx.send(event).unwrap();
        }),
    );
    let a = loader.load("https://site.example/a".into());
    let timeout = Duration::from_secs(5);
    assert_eq!(entered_rx.recv_timeout(timeout).unwrap(), a);
    // A completion has won, but its callback has not yet delivered Ready.
    loader.cancel(a);
    let next = loader.load("https://site.example/next".into());
    release_tx.send(()).unwrap();
    let mut ready = Vec::new();
    while ready.last() != Some(&next) {
        match events_rx.recv_timeout(timeout).unwrap() {
            PageEvent::Ready(id, _) => ready.push(id),
            PageEvent::Progress(_, _) => {}
            event => panic!("unexpected terminal event: {event:?}"),
        }
    }
    assert_eq!(ready, [a, next]);
}

#[test]
fn prepare_article_output_has_the_documented_shape() {
    let meta = ArticleMeta {
        title: "T & U".into(),
        source: "S".into(),
        author: String::new(),
        date: "D".into(),
        url: String::new(),
        discussion: Some("12 comments".into()),
    };
    let out = prepare_article("<p>Hi</p>", None, &meta, &AssetMap::new()).html;
    assert_eq!(
        out,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>T &amp; U</title></head><body>\
         <h1>T &amp; U</h1><p class=\"inoink-meta\">S \u{b7} D</p><hr/><p>Hi</p>\
         <p class=\"inoink-switch\"><a href=\"inoink-comments:\">12 comments</a></p></body></html>\n"
    );
}
