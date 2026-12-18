//! Optional original-page extraction: pick the main content element of a fetched page.
//!
//! This is an InoInk feature, not an Inoreader API. It never sends credentials, only fetches
//! public https pages, and cannot recover paywalled or login-only text.

use super::images::{fetch_following, Fetcher, ImageLimits};
use crate::error::{Error, Result};
use html5ever::serialize::{serialize, SerializeOpts};
use html5ever::tendril::TendrilSink;
use html5ever::{parse_document, ParseOpts};
use markup5ever_rcdom::{Handle, NodeData, RcDom, SerializableHandle};
use std::sync::atomic::AtomicBool;
use url::Url;

/// Pages whose extracted text is shorter than this are reported as failed.
pub const MIN_TEXT_CHARS: usize = 400;

fn name(n: &Handle) -> Option<String> {
    if let NodeData::Element { name, .. } = &n.data {
        Some(name.local.to_string())
    } else {
        None
    }
}

fn attr(n: &Handle, key: &str) -> Option<String> {
    if let NodeData::Element { attrs, .. } = &n.data {
        attrs.borrow().iter().find(|a| &*a.name.local == key).map(|a| a.value.to_string())
    } else {
        None
    }
}

fn text_len(n: &Handle, depth: usize) -> usize {
    if depth > 64 {
        return 0;
    }
    match &n.data {
        NodeData::Text { contents } => contents.borrow().split_whitespace().map(|w| w.chars().count() + 1).sum(),
        NodeData::Element { .. } => {
            let nm = name(n).unwrap_or_default();
            if matches!(nm.as_str(), "script" | "style" | "nav" | "footer" | "aside" | "form" | "noscript") {
                return 0;
            }
            n.children.borrow().iter().map(|c| text_len(c, depth + 1)).sum()
        }
        _ => 0,
    }
}

/// Paragraph text only: the signal that distinguishes an article body from menus and widgets.
fn paragraph_score(n: &Handle, depth: usize) -> usize {
    if depth > 64 {
        return 0;
    }
    let mut score = 0;
    for c in n.children.borrow().iter() {
        match name(c).as_deref() {
            Some("p") | Some("pre") | Some("blockquote") | Some("li") => {
                let l = text_len(c, 0);
                if l >= 40 {
                    score += l;
                }
            }
            Some("script") | Some("style") | Some("nav") | Some("footer") | Some("aside") | Some("form") => {}
            Some(_) => score += paragraph_score(c, depth + 1),
            None => {}
        }
    }
    score
}

fn collect(n: &Handle, depth: usize, out: &mut Vec<(Handle, String, usize)>) {
    if depth > 64 {
        return;
    }
    for c in n.children.borrow().iter() {
        if let Some(nm) = name(c) {
            if matches!(nm.as_str(), "article" | "main" | "div" | "section") || attr(c, "role").as_deref() == Some("main") {
                let s = paragraph_score(c, 0);
                if s > 0 {
                    out.push((c.clone(), nm.clone(), s));
                }
            }
            collect(c, depth + 1, out);
        }
    }
}

/// The title of a page: its `og:title`, else its `<title>`, with whitespace collapsed.
pub fn page_title(html: &str) -> Option<String> {
    let dom = parse_document(RcDom::default(), ParseOpts::default()).one(html);
    document_title(&dom)
}

fn document_title(dom: &RcDom) -> Option<String> {
    fn preorder(root: &Handle) -> impl Iterator<Item = Handle> {
        let mut pending = vec![root.clone()];
        std::iter::from_fn(move || {
            let node = pending.pop()?;
            pending.extend(node.children.borrow().iter().rev().cloned());
            Some(node)
        })
    }

    let (mut og, mut title) = (None, None);
    for node in preorder(&dom.document) {
        match &node.data {
            NodeData::Element { name, .. } if &*name.local == "meta" && og.is_none() => {
                if attr(&node, "property").as_deref() == Some("og:title") {
                    og = attr(&node, "content");
                }
            }
            NodeData::Element { name, .. } if &*name.local == "title" && title.is_none() => {
                let mut text = String::new();
                for child in preorder(&node) {
                    if let NodeData::Text { contents } = &child.data {
                        text.push_str(&contents.borrow());
                    }
                }
                title = Some(text);
            }
            _ => {}
        }
        if og.is_some() && title.is_some() {
            break;
        }
    }
    let clean = |t: String| {
        let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
        (!t.is_empty()).then_some(t)
    };
    og.and_then(clean).or_else(|| title.and_then(clean))
}

/// Returns the inner HTML of the likely main content element, if there is one.
pub fn extract_main(html: &str) -> Option<String> {
    let dom = parse_document(RcDom::default(), ParseOpts::default()).one(html);
    let mut cands = Vec::new();
    collect(&dom.document, 0, &mut cands);
    let best = cands.iter().map(|(_, _, s)| *s).max()?;
    // Prefer a semantic element when it holds most of the text, else the strongest candidate
    // with the fewest descendants (the tightest container).
    let pick = cands
        .iter()
        .filter(|(_, n, s)| (n == "article" || n == "main") && *s * 10 >= best * 6)
        .min_by_key(|(_, _, s)| std::cmp::Reverse(*s))
        .or_else(|| cands.iter().filter(|(_, _, s)| *s * 10 >= best * 9).min_by_key(|(_, _, s)| *s))?;
    let mut out = Vec::new();
    serialize(&mut out, &SerializableHandle::from(pick.0.clone()), SerializeOpts::default()).ok()?;
    String::from_utf8(out).ok()
}

/// A selected, readable public page. The title is metadata, not a quality signal.
pub struct ReadingPage {
    pub title: Option<String>,
    pub html: String,
    pub(crate) min_prose_chars: usize,
}

pub(super) const NORMAL_READING_CHARS: usize = 200;
const SHORT_READING_CHARS: usize = 120;

fn reading_prune(n: &Handle, depth: usize) {
    if depth > 64 {
        n.children.borrow_mut().clear();
        return;
    }
    n.children.borrow_mut().retain(|c| {
        let tag = name(c).unwrap_or_default();
        if matches!(tag.as_str(), "script" | "style" | "nav" | "header" | "footer" | "aside" | "form" | "dialog" | "noscript")
            || attr(c, "hidden").is_some()
            || attr(c, "style").is_some_and(|style| {
                style.split(';').filter_map(|part| part.split_once(':')).any(|(key, value)| {
                    let value = value.trim().trim_end_matches("!important").trim();
                    (key.trim().eq_ignore_ascii_case("display") && value.eq_ignore_ascii_case("none"))
                        || (key.trim().eq_ignore_ascii_case("visibility") && value.eq_ignore_ascii_case("hidden"))
                })
            })
            || attr(c, "aria-hidden").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || attr(c, "aria-modal").is_some_and(|v| v.eq_ignore_ascii_case("true"))
        {
            return false;
        }
        let blocked = [
            "cookie-banner",
            "cookie-consent",
            "consent-banner",
            "newsletter-signup",
            "related-posts",
            "related-articles",
            "advertisement",
        ];
        if ["class", "id"].iter().filter_map(|k| attr(c, k)).any(|v| v.split_whitespace().any(|t| blocked.contains(&t))) {
            return false;
        }
        reading_prune(c, depth + 1);
        true
    });
}

fn reading_text(n: &Handle, linked: bool, plain: &mut String, links: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    match &n.data {
        NodeData::Text { contents } => {
            let out = if linked { links } else { plain };
            out.push_str(&contents.borrow());
            out.push(' ');
            return;
        }
        NodeData::Element { .. } if matches!(name(n).as_deref(), Some("head" | "title")) => return,
        _ => {}
    }
    let linked = linked || name(n).as_deref() == Some("a");
    for c in n.children.borrow().iter() {
        reading_text(c, linked, plain, links, depth + 1);
    }
}

fn normalized(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn nonlink_len(n: &Handle) -> usize {
    let (mut plain, mut links) = (String::new(), String::new());
    reading_text(n, false, &mut plain, &mut links, 0);
    normalized(&plain).chars().count()
}

fn reading_blocks(n: &Handle, blocks: &mut Vec<usize>, depth: usize) {
    if depth > 64 {
        return;
    }
    if matches!(name(n).as_deref(), Some("p" | "pre" | "blockquote" | "li" | "td" | "th")) {
        // Count nested scoring blocks separately, not their text twice.
        let mut plain = String::new();
        fn own(n: &Handle, linked: bool, out: &mut String, depth: usize) {
            if depth > 64 {
                return;
            }
            if depth > 0 && matches!(name(n).as_deref(), Some("p" | "pre" | "blockquote" | "li" | "td" | "th")) {
                return;
            }
            if let NodeData::Text { contents } = &n.data {
                if !linked {
                    out.push_str(&contents.borrow());
                    out.push(' ');
                }
                return;
            }
            let linked = linked || name(n).as_deref() == Some("a");
            for c in n.children.borrow().iter() {
                own(c, linked, out, depth + 1);
            }
        }
        own(n, false, &mut plain, 0);
        blocks.push(normalized(&plain).chars().count());
    }
    for c in n.children.borrow().iter() {
        reading_blocks(c, blocks, depth + 1);
    }
}

fn reading_counts(n: &Handle, lists: &mut usize, rows: &mut usize, depth: usize) {
    if depth > 64 {
        return;
    }
    if name(n).as_deref() == Some("li") && nonlink_len(n) >= 20 {
        *lists += 1;
    }
    if name(n).as_deref() == Some("tr") {
        let cells = n.children.borrow().iter().filter(|c| name(c).as_deref() == Some("td") && nonlink_len(c) >= 8).count();
        if cells >= 2 {
            *rows += 1;
        }
    }
    for c in n.children.borrow().iter() {
        reading_counts(c, lists, rows, depth + 1);
    }
}

struct Candidate {
    node: Handle,
    score: usize,
    depth: usize,
    semantic: bool,
    min_prose_chars: usize,
}

fn reading_candidates(n: &Handle, depth: usize, out: &mut Vec<Candidate>) {
    if depth > 64 {
        return;
    }
    let tag = name(n).unwrap_or_default();
    let semantic = matches!(tag.as_str(), "article" | "main") || attr(n, "role").is_some_and(|v| v.eq_ignore_ascii_case("main"));
    if semantic || matches!(tag.as_str(), "div" | "section" | "body") {
        let (mut plain, mut links) = (String::new(), String::new());
        reading_text(n, false, &mut plain, &mut links, 0);
        let p = normalized(&plain).chars().count();
        let l = normalized(&links).chars().count();
        let mut blocks = Vec::new();
        reading_blocks(n, &mut blocks, 0);
        let (mut lists, mut rows) = (0, 0);
        reading_counts(n, &mut lists, &mut rows, 0);
        let normal = p >= NORMAL_READING_CHARS && (blocks.iter().filter(|&&b| b >= 40).count() >= 2 || blocks.iter().any(|&b| b >= 160));
        let short = semantic && p >= SHORT_READING_CHARS && (lists >= 3 || rows >= 2);
        if l < p && (normal || short) {
            let min_prose_chars = if short { SHORT_READING_CHARS } else { NORMAL_READING_CHARS };
            out.push(Candidate { node: n.clone(), score: blocks.iter().sum(), depth, semantic, min_prose_chars });
        }
    }
    for c in n.children.borrow().iter() {
        reading_candidates(c, depth + 1, out);
    }
}

fn linearize_tables(n: &Handle, depth: usize) {
    if depth > 64 {
        return;
    }
    let children = n.children.borrow().clone();
    let mut replacement = Vec::new();
    for c in children {
        if name(&c).as_deref() == Some("table") && has_spans(&c, 0) {
            let mut markup = String::new();
            table_lines(&c, &mut markup, 0);
            let dom = super::sanitize::parse(&markup);
            if let Some(root) = dom.document.children.borrow().first() {
                replacement.extend(root.children.borrow_mut().drain(..));
            };
        } else {
            linearize_tables(&c, depth + 1);
            replacement.push(c);
        }
    }
    *n.children.borrow_mut() = replacement;
}

fn has_spans(n: &Handle, depth: usize) -> bool {
    depth <= 64
        && (["colspan", "rowspan"].iter().any(|k| attr(n, k).and_then(|v| v.trim().parse::<u32>().ok()).is_some_and(|v| v > 1))
            || n.children.borrow().iter().any(|c| has_spans(c, depth + 1)))
}

fn table_lines(n: &Handle, out: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    match name(n).as_deref() {
        Some("caption") => {
            let (mut p, mut l) = (String::new(), String::new());
            // Cell content, including links, is text in the fallback.
            all_text(n, &mut p, 0);
            l.push_str(&normalized(&p));
            if !l.is_empty() {
                out.push_str("<p>");
                super::sanitize::esc(&l, out);
                out.push_str("</p>");
            }
            return;
        }
        Some("tr") => {
            let cells: Vec<String> = n
                .children
                .borrow()
                .iter()
                .filter(|c| matches!(name(c).as_deref(), Some("td" | "th")))
                .filter_map(|c| {
                    let mut s = String::new();
                    all_text(c, &mut s, 0);
                    let s = normalized(&s);
                    (!s.is_empty()).then_some(s)
                })
                .collect();
            if !cells.is_empty() {
                out.push_str("<p>");
                super::sanitize::esc(&cells.join(" | "), out);
                out.push_str("</p>");
            }
            return;
        }
        _ => {}
    }
    for c in n.children.borrow().iter() {
        table_lines(c, out, depth + 1);
    }
}

fn all_text(n: &Handle, out: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    if let NodeData::Text { contents } = &n.data {
        out.push_str(&contents.borrow());
        out.push(' ');
    }
    for c in n.children.borrow().iter() {
        all_text(c, out, depth + 1);
    }
}

/// Select a readable subtree without changing the original-page extraction policy.
pub fn extract_reading_page(html: &str) -> Option<ReadingPage> {
    try_extract_reading_page(html).ok().flatten()
}

pub(crate) fn try_extract_reading_page(html: &str) -> Result<Option<ReadingPage>> {
    let dom = super::reading_html::parse(html, false)?;
    Ok(reading_page(&dom))
}

fn reading_page(dom: &RcDom) -> Option<ReadingPage> {
    let title = document_title(dom);
    reading_prune(&dom.document, 0);
    let mut candidates = Vec::new();
    reading_candidates(&dom.document, 0, &mut candidates);
    let best = candidates.iter().map(|c| c.score).max()?;
    let pick = candidates
        .iter()
        .filter(|c| c.semantic && c.score * 10 >= best * 6)
        .max_by_key(|c| (c.score, c.depth))
        .or_else(|| candidates.iter().filter(|c| c.score * 10 >= best * 9).max_by_key(|c| c.depth))?;
    linearize_tables(&pick.node, 0);
    let mut out = Vec::new();
    serialize(&mut out, &SerializableHandle::from(pick.node.clone()), SerializeOpts::default()).ok()?;
    Some(ReadingPage { title, html: String::from_utf8(out).ok()?, min_prose_chars: pick.min_prose_chars })
}

#[derive(Debug, PartialEq)]
pub enum Extraction {
    Extracted {
        html: String,
        chars: usize,
    },
    /// Nothing better than the feed content was found.
    Failed(String),
}

/// Fetches `page_url` (https only) and extracts its main content. `feed_chars` is the length of
/// the text (in characters) already available from the API; extraction must beat it.
pub fn extract_original(
    f: &dyn Fetcher,
    page_url: &str,
    feed_chars: usize,
    limits: &ImageLimits,
    cancel: &AtomicBool,
) -> Result<Extraction> {
    extract_original_bounded(f, page_url, feed_chars, limits, cancel, None)
}

/// Extracts an original page using the same preparation budgets as its eventual consumer.
pub fn extract_original_bounded(
    f: &dyn Fetcher,
    page_url: &str,
    feed_chars: usize,
    limits: &ImageLimits,
    cancel: &AtomicBool,
    preparation_limits: Option<super::PreparationLimits>,
) -> Result<Extraction> {
    let url = Url::parse(page_url).map_err(|_| Error::InvalidRequest("bad article URL".into()))?;
    if url.scheme() != "https" {
        return Ok(Extraction::Failed("the original page is not served over https".into()));
    }
    let fetched = match fetch_following(f, &url, limits, cancel) {
        Ok(r) => r,
        Err(Error::InvalidRequest(m)) if m == "status 401" || m == "status 403" => {
            return Ok(Extraction::Failed("the site refused the download; it may need a login".into()))
        }
        Err(Error::InvalidRequest(m)) => return Ok(Extraction::Failed(format!("the page could not be loaded ({m})"))),
        Err(e) => return Err(e),
    };
    if !fetched.content_type.as_deref().map(|c| c.to_ascii_lowercase().contains("html")).unwrap_or(false) {
        return Ok(Extraction::Failed("the page is not HTML".into()));
    }
    let page = String::from_utf8_lossy(&fetched.body).into_owned();
    let Some(main) = extract_main(&page) else {
        return Ok(Extraction::Failed("no article text was found on the page".into()));
    };
    let meta = super::ArticleMeta::default();
    let assets = super::AssetMap::new();
    let probe = match preparation_limits {
        Some(limits) => match super::prepare_article_bounded(&main, Some(page_url), &meta, &assets, limits) {
            Some(article) => article,
            None => return Ok(Extraction::Failed("the article exceeds preparation limits".into())),
        },
        None => super::prepare_article(&main, Some(page_url), &meta, &assets),
    };
    let chars = probe.text.chars().count();
    if chars < MIN_TEXT_CHARS || chars <= feed_chars {
        return Ok(Extraction::Failed("the page has no more text than the feed already provided (it may need a login)".into()));
    }
    Ok(Extraction::Extracted { html: main, chars })
}
