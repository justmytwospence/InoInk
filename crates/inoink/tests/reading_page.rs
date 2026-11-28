use inoink::content::extract::extract_reading_page;
use inoink::content::sanitize::prepare_reading_page;
use inoink::content::{asset_name, prepare_article, ArticleMeta, AssetMap, AssetState};

#[test]
fn selects_readable_content_and_removes_chrome() {
    let prose = "Real prose about JavaScript and login remains readable to everyone. ".repeat(4);
    let html = format!("<title> Page title </title><nav>{prose}</nav><article><h2>Heading</h2><p>{prose}</p><p>{prose}</p><div class='cookie-consent'>Discard me</div><div hidden>{prose}</div><figure><img src='/photo.png' alt='Photo'><figcaption>Caption</figcaption></figure><table><tr><th>Header</th><th>Other</th></tr><tr><td>First cell</td><td>Second cell</td></tr></table></article>");
    let page = extract_reading_page(&html).unwrap();
    assert_eq!(page.title.as_deref(), Some("Page title"));
    assert!(!page.html.contains("Discard me"));
    let prepared = prepare_reading_page(&page.html, "https://example.com/path", &ArticleMeta::default(), &AssetMap::new()).unwrap();
    assert!(prepared.html.contains("<table>"));
    assert!(prepared.html.contains("Caption"));
    assert!(prepared.html.contains("Photo"));
    assert!(!prepared.html.contains("retry"));
    assert_eq!(prepared.assets[0].url, "https://example.com/photo.png");
}

#[test]
fn rejects_chrome_hidden_links_and_metadata() {
    let long = "Long irrelevant text ".repeat(30);
    for html in [
        format!("<title>{long}</title><main><img alt='{long}'><p>short</p></main>"),
        format!("<form>{long}</form><div aria-modal='true'>{long}</div>"),
        format!("<main><a href='/'> {long} </a><p>Short text</p></main>"),
    ] {
        assert!(extract_reading_page(&html).is_none());
    }
}

#[test]
fn linked_page_parser_bounds_nesting_in_documents_and_fragments() {
    let prose = "Prose that remains readable even if unrelated markup is pruned. ".repeat(6);
    for tag in ["<div>", "<div/>"] {
        let nested = tag.repeat(2048);
        let html = format!("<article><p>{prose}</p></article><nav>{nested}</nav>");
        assert!(extract_reading_page(&html).is_none());
        assert!(prepare_reading_page(&html, "https://example.com/", &ArticleMeta::default(), &AssetMap::new()).is_none());
    }

    // Tag-like strings in raw text and comments do not contribute to parser nesting.
    let fake_tags = "<div>".repeat(2048);
    let html = format!("<script>'{fake_tags}'</script><!-- {fake_tags} --><article><p>{prose}</p></article>");
    let page = extract_reading_page(&html).unwrap();
    assert!(page.html.contains("Prose that remains readable"));
}

#[test]
fn short_semantic_lists_and_complex_tables() {
    let list = "<article><ul><li>First substantial list item with several words.</li><li>Second substantial list item with several words.</li><li>Third substantial list item with several words.</li></ul></article>";
    assert!(extract_reading_page(list).is_some());
    let table = "<main><table><caption>Results</caption><tr><td colspan='2'>First substantial value</td><td>Second substantial value</td></tr><tr><td>Third substantial value</td><td>Fourth substantial value</td></tr><tr><td>Fifth substantial value</td><td>Sixth substantial value</td></tr></table></main>";
    let page = extract_reading_page(table).unwrap();
    assert!(!page.html.contains("<table"));
    for text in [
        "Results",
        "First substantial value",
        "Second substantial value",
        "Third substantial value",
        "Fourth substantial value",
        "Fifth substantial value",
        "Sixth substantial value",
    ] {
        assert!(page.html.contains(text), "missing {text}: {}", page.html);
    }
}

#[test]
fn linked_page_caps_discovery_in_order_but_keeps_later_placeholders_and_repeats() {
    let base = "https://example.com/";
    let meta = ArticleMeta::default();
    let mut html = String::from(r"<img src='0.png'><img src='0.png'>\(x\)");
    for i in 1..20 {
        html.push_str(&format!("<img src='{i}.png' alt='Image {i}'>"));
    }
    html.push_str("<img src='0.png'>");
    let assets = AssetMap::from([(asset_name("https://example.com/0.png"), AssetState::Done("zero.png".into()))]);
    let prepared = prepare_reading_page(&html, base, &meta, &assets).unwrap();
    let mut expected = vec!["https://example.com/0.png".to_string(), "inoink-math:i:x".into()];
    expected.extend((1..7).map(|i| format!("https://example.com/{i}.png")));
    assert_eq!(prepared.assets.iter().map(|asset| &asset.url).collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>());
    assert_eq!(prepared.placeholders, 19);
    assert_eq!(prepared.html.matches("assets/zero.png").count(), 3);
    assert!(prepared.html.contains(">Image 19</p>"));
    assert_eq!(prepare_article(&html, Some(base), &meta, &assets).assets.len(), 21);
}

#[test]
fn picture_uses_supported_unconditional_source_and_fallback() {
    let html = "<picture><source media='(min-width: 2px)' srcset='media.png'><source type='image/avif' srcset='bad.avif'><source type='image/png' srcset=' , '><source type='image/jpeg'><source type='image/webp' srcset='small.webp 400w, large.webp 1200w'><img src='fallback.png' alt='image'></picture><picture><source type='image/avif' srcset='bad.avif'><img src='fallback.png'></picture>";
    let prepared = prepare_reading_page(html, "https://example.com/a/", &ArticleMeta::default(), &AssetMap::new()).unwrap();
    let urls: Vec<_> = prepared.assets.iter().map(|a| a.url.as_str()).collect();
    assert_eq!(urls, ["https://example.com/a/large.webp", "https://example.com/a/fallback.png"]);
}

#[test]
fn large_picture_selects_its_source_once_for_all_direct_images() {
    let count = 20_000;
    let imgs = "<img src='fallback.png'>".repeat(count);
    let html = format!("<picture>{imgs}<span><img src='nested.png'></span><source srcset='chosen.webp'></picture>");
    let prepared = prepare_reading_page(&html, "https://example.com/", &ArticleMeta::default(), &AssetMap::new()).unwrap();
    let urls: Vec<_> = prepared.assets.iter().map(|a| a.url.as_str()).collect();
    assert_eq!(urls, ["https://example.com/chosen.webp", "https://example.com/nested.png"]);
    assert_eq!(prepared.placeholders, count + 1);
}

#[test]
fn linked_page_bounds_escaped_xhtml_including_the_document_wrapper() {
    let meta = ArticleMeta { title: "\"".repeat(800_000), ..Default::default() };
    assert!(prepare_reading_page("<p>Text</p>", "https://example.com/", &meta, &AssetMap::new()).is_none());
}
