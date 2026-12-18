//! HTML5 parse + allow-list serialization to XHTML.
//!
//! Plato's HTML engine reads XML, so the output must be well-formed: void elements are
//! self-closed and only `&amp; &lt; &gt; &quot;` entities are emitted. Scripts, styles, forms,
//! frames, event handlers and every non-http(s) URL are removed.

use super::math::{self, MathMode};
use super::{asset_name, ArticleMeta, AssetMap, AssetRef, AssetState, PreparedArticle, MAX_HTML, RETRY_SCHEME};
use html5ever::tendril::TendrilSink;
use html5ever::{local_name, ns, parse_fragment, ParseOpts, QualName};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use std::collections::HashSet;
use url::Url;

const MAX_DEPTH: usize = 48;
pub(crate) const MAX_READING_ASSETS: usize = 8;
pub(crate) const MAX_READING_URL_BYTES: usize = 8192;
const MAX_READING_HTML: usize = 8 * 1024 * 1024;
// Charge relative URL resolution even when the URL never reaches the output (e.g. images).
const MAX_READING_URL_WORK: usize = MAX_READING_HTML;
/// Candidates wider than this are not preferred from a `srcset`.
const PREFERRED_WIDTH: u32 = 1600;

const DROP_WITH_CONTENT: &[&str] = &[
    "script", "style", "iframe", "frame", "frameset", "object", "embed", "form", "input", "button", "select", "textarea", "noscript",
    "template", "link", "meta", "base", "head", "title", "svg", "math", "video", "audio", "canvas", "applet", "map", "dialog", "option",
    "optgroup", "datalist", "source", "track", "param",
];

const BLOCK_TO_DIV: &[&str] = &[
    "div", "section", "article", "header", "footer", "main", "aside", "nav", "details", "summary", "address", "center", "hgroup",
    "fieldset", "figure", "picture", "legend",
];
const PASS_THROUGH: &[&str] = &[
    "p",
    "blockquote",
    "pre",
    "ul",
    "ol",
    "li",
    "dl",
    "dt",
    "dd",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "caption",
    "em",
    "strong",
    "b",
    "i",
    "u",
    "s",
    "del",
    "ins",
    "sub",
    "sup",
    "small",
    "mark",
    "cite",
    "abbr",
    "q",
    "kbd",
    "samp",
    "var",
    "code",
    "time",
    "tt",
    "big",
];
const INLINE_RENAME: &[(&str, &str)] = &[
    ("strike", "s"),
    ("dfn", "em"),
    ("font", "span"),
    ("label", "span"),
    ("bdi", "span"),
    ("bdo", "span"),
    ("data", "span"),
    ("wbr", "span"),
    ("ruby", "span"),
    ("rt", "span"),
    ("rp", "span"),
    ("output", "span"),
];

fn xml_char(c: char) -> bool {
    (c >= ' ' || matches!(c, '\n' | '\t')) && !matches!(c, '\u{fffe}' | '\u{ffff}')
}

fn escape(s: &str, attribute: bool, mut write: impl FnMut(&str) -> bool) {
    for c in s.chars() {
        let mut buf = [0; 4];
        let piece = match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' if attribute => "&quot;",
            c if !xml_char(c) => continue,
            c => c.encode_utf8(&mut buf),
        };
        if !write(piece) {
            break;
        }
    }
}

pub(crate) fn esc(s: &str, out: &mut String) {
    escape(s, true, |piece| {
        out.push_str(piece);
        true
    });
}

struct Output {
    value: String,
    limit: usize,
    exceeded: bool,
}

impl Output {
    fn new(limit: usize) -> Self {
        Self { value: String::new(), limit, exceeded: false }
    }

    fn push_str(&mut self, s: &str) {
        if s.len() > self.limit - self.value.len() {
            self.exceeded = true;
        }
        if !self.exceeded {
            self.value.push_str(s);
        }
    }

    fn push(&mut self, c: char) {
        self.push_str(c.encode_utf8(&mut [0; 4]));
    }

    fn escape(&mut self, s: &str, attribute: bool) {
        escape(s, attribute, |piece| {
            self.push_str(piece);
            !self.exceeded
        });
    }
}

fn attr(node: &Handle, name: &str) -> Option<String> {
    if let NodeData::Element { attrs, .. } = &node.data {
        for a in attrs.borrow().iter() {
            if &*a.name.local == name {
                return Some(a.value.to_string());
            }
        }
    }
    None
}

fn tag(node: &Handle) -> Option<String> {
    if let NodeData::Element { name, .. } = &node.data {
        Some(name.local.to_string())
    } else {
        None
    }
}

/// Resolves `raw` against `base`, accepting only http and https.
pub fn resolve_url(base: Option<&Url>, raw: &str) -> Option<Url> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let u = match base {
        Some(b) => b.join(raw).ok()?,
        None => Url::parse(raw).ok()?,
    };
    match u.scheme() {
        "http" | "https" if u.host_str().is_some() => Some(u),
        _ => None,
    }
}

/// Picks one URL from a `srcset` value: the widest candidate not above [`PREFERRED_WIDTH`],
/// otherwise the narrowest above it. Candidates without a descriptor count as 1x (width 0).
pub fn pick_srcset(srcset: &str) -> Option<String> {
    let mut within: Option<(u32, &str)> = None;
    let mut above: Option<(u32, &str)> = None;
    // URLs may contain commas, so split on descriptor boundaries: "url 480w, url2 800w".
    for part in srcset.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let mut it = part.split_whitespace();
        let Some(url) = it.next() else { continue };
        let width = it
            .next()
            .and_then(|d| {
                d.strip_suffix('w')
                    .and_then(|n| n.parse::<u32>().ok())
                    .or_else(|| d.strip_suffix('x').and_then(|n| n.parse::<f32>().ok()).map(|x| (x * 800.0) as u32))
            })
            .unwrap_or(0);
        if width <= PREFERRED_WIDTH {
            if within.is_none_or(|(w, _)| width >= w) {
                within = Some((width, url));
            }
        } else if above.is_none_or(|(w, _)| width < w) {
            above = Some((width, url));
        }
    }
    within.or(above).map(|(_, url)| url.to_string())
}

fn is_placeholder_src(s: &str) -> bool {
    let s = s.trim();
    s.is_empty() || s.starts_with("data:") || s.ends_with("blank.gif") || s.contains("spacer.gif") || s.contains("1x1")
}

fn picture_source(picture: &Handle) -> Option<String> {
    picture.children.borrow().iter().find_map(|source| {
        if tag(source).as_deref() != Some("source")
            || attr(source, "media").is_some()
            || attr(source, "type")
                .is_some_and(|t| !matches!(t.trim().to_ascii_lowercase().as_str(), "image/png" | "image/jpeg" | "image/webp" | "image/gif"))
        {
            return None;
        }
        attr(source, "srcset").and_then(|s| pick_srcset(&s)).filter(|s| !is_placeholder_src(s))
    })
}

/// The image URL an `<img>` points at, considering common lazy-loading attributes.
pub fn image_source(node: &Handle) -> Option<String> {
    if let Some(parent) = node.parent.take().and_then(|p| p.upgrade()) {
        node.parent.set(Some(std::rc::Rc::downgrade(&parent)));
        if tag(&parent).as_deref() == Some("picture") {
            if let Some(src) = picture_source(&parent) {
                return Some(src);
            }
        }
    }
    img_source(node)
}

fn img_source(node: &Handle) -> Option<String> {
    for key in ["data-src", "data-lazy-src", "data-original", "data-lazy", "data-hi-res-src", "data-full-src"] {
        if let Some(v) = attr(node, key) {
            if !is_placeholder_src(&v) {
                return Some(v);
            }
        }
    }
    for key in ["data-srcset", "data-lazy-srcset", "srcset"] {
        if let Some(v) = attr(node, key) {
            if let Some(u) = pick_srcset(&v) {
                if !is_placeholder_src(&u) {
                    return Some(u);
                }
            }
        }
    }
    attr(node, "src").filter(|s| !is_placeholder_src(s))
}

fn safe_id(s: &str) -> Option<String> {
    let s = s.trim();
    if !s.is_empty() && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.')) {
        Some(s.to_string())
    } else {
        None
    }
}

const SKIP_MATH_CLASSES: &[&str] = &[
    "katex-html",
    "MathJax_Preview",
    "MathJax",
    "MathJax_Display",
    "MathJax_CHTML",
    "MathJax_SVG",
    "MathJax_SVG_Display",
    "MJX_Assistive_MathML",
];

fn has_class(node: &Handle, token: &str) -> bool {
    attr(node, "class").is_some_and(|c| c.split_whitespace().any(|t| t == token))
}

fn class_starts_with(node: &Handle, prefix: &str) -> bool {
    attr(node, "class").is_some_and(|c| c.split_whitespace().any(|t| t.starts_with(prefix)))
}

fn first_descendant(node: &Handle, local_name: &str) -> Option<Handle> {
    fn go(node: &Handle, name: &str, depth: usize) -> Option<Handle> {
        if depth > MAX_DEPTH {
            return None;
        }
        for c in node.children.borrow().iter() {
            if tag(c).as_deref() == Some(name) {
                return Some(c.clone());
            }
            if let Some(f) = go(c, name, depth + 1) {
                return Some(f);
            }
        }
        None
    }
    go(node, local_name, 0)
}

fn text_content(node: &Handle) -> String {
    fn go(node: &Handle, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        if let NodeData::Text { contents } = &node.data {
            out.push_str(&contents.borrow());
        }
        for c in node.children.borrow().iter() {
            go(c, out, depth + 1);
        }
    }
    let mut s = String::new();
    go(node, &mut s, 0);
    s
}

/// Independent resource limits for preparing an article.
#[derive(Clone, Copy, Debug)]
pub struct PreparationLimits {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_url_bytes: usize,
    pub max_url_work: usize,
    pub external_links: bool,
}

struct ReadingLimits {
    link_depth: usize,
    prose_chars: usize,
}

impl ReadingLimits {
    // Count normalized, emitted prose only, not metadata, link labels or asset placeholders.
    fn note_text(&mut self, t: &str) {
        use super::extract::NORMAL_READING_CHARS;
        if self.link_depth > 0 || self.prose_chars >= NORMAL_READING_CHARS {
            return;
        }
        let mut space = self.prose_chars > 0;
        for c in t.chars().filter(|&c| xml_char(c)) {
            if c.is_whitespace() {
                space = self.prose_chars > 0;
            } else {
                self.prose_chars += 1 + usize::from(space);
                if self.prose_chars >= NORMAL_READING_CHARS {
                    break;
                }
                space = false;
            }
        }
    }
}

struct Ctx<'a> {
    base: Option<Url>,
    assets: &'a AssetMap,
    out: Output,
    text: Output,
    reading: Option<ReadingLimits>,
    limits: Option<PreparationLimits>,
    url_work_left: usize,
    refs: Vec<AssetRef>,
    seen_refs: HashSet<String>,
    max_refs: usize,
    placeholders: usize,
    in_pre: bool,
    /// Depth inside `code`, `kbd`, `samp` and `tt`, where TeX delimiters are literal.
    in_code: usize,
    /// False for comment fragments: images become their alt text.
    images: bool,
    retry_images: bool,
}

impl Ctx<'_> {
    fn exceeded(&self) -> bool {
        self.out.exceeded || self.text.exceeded
    }

    fn resolve(&mut self, raw: &str) -> Option<Url> {
        let raw = raw.trim();
        if let Some(limits) = self.limits {
            if raw.is_empty() || raw.len() > limits.max_url_bytes {
                return None;
            }
            // Even a tiny relative path can require copying a long base on every join.
            let work = raw.len().saturating_add(self.base.as_ref().map_or(0, |b| b.as_str().len()));
            if work > self.url_work_left {
                self.out.exceeded = true;
                return None;
            }
            self.url_work_left -= work;
        }
        resolve_url(self.base.as_ref(), raw).filter(|u| self.limits.is_none_or(|l| u.as_str().len() <= l.max_url_bytes))
    }

    fn text_break(&mut self) {
        if !self.text.value.ends_with([' ', '\n']) && !self.text.value.is_empty() {
            self.text.push(' ');
        }
    }

    fn note_asset(&mut self, url: &str) -> String {
        let name = asset_name(url);
        if self.refs.len() < self.max_refs && self.seen_refs.insert(name.clone()) {
            self.refs.push(AssetRef { name: name.clone(), url: url.to_string() });
        }
        name
    }

    fn image(&mut self, node: &Handle, picture: Option<&str>) {
        let alt = attr(node, "alt").unwrap_or_default();
        let fallback;
        let src = if self.images && picture.is_none() {
            fallback = img_source(node);
            fallback.as_deref()
        } else {
            picture
        };
        let Some(src) = src else {
            // No usable source: keep the alt text so nothing is silently lost.
            if !alt.trim().is_empty() {
                self.out.push_str("<em>");
                self.out.escape(alt.trim(), true);
                self.out.push_str("</em>");
                self.text.push_str(alt.trim());
            }
            return;
        };
        let Some(url) = self.resolve(src) else {
            return;
        };
        let name = self.note_asset(url.as_str());
        match self.assets.get(&name) {
            Some(AssetState::Done(file)) => {
                self.out.push_str("<img src=\"assets/");
                self.out.escape(file, true);
                self.out.push_str("\" alt=\"");
                self.out.escape(&alt, true);
                self.out.push_str("\"/>");
            }
            state => {
                self.placeholders += 1;
                let label = if !self.retry_images || matches!(state, Some(AssetState::Failed)) {
                    "Image unavailable"
                } else {
                    "Image not downloaded"
                };
                if !self.retry_images {
                    self.out.push_str("<p class=\"inoink-missing\">");
                    self.out.escape(if alt.trim().is_empty() { label } else { alt.trim() }, true);
                    self.out.push_str("</p>");
                    return;
                }
                self.out.push_str("<p class=\"inoink-missing\"><a href=\"");
                self.out.push_str(RETRY_SCHEME);
                self.out.push_str(&name);
                self.out.push_str("\">[");
                self.out.push_str(label);
                self.out.push_str(" \u{2014} retry]</a>");
                if !alt.trim().is_empty() {
                    self.out.push(' ');
                    self.out.escape(alt.trim(), true);
                }
                self.out.push_str("</p>");
            }
        }
    }

    fn emit_text(&mut self, t: &str) {
        let smart;
        let t = if self.in_pre || self.in_code > 0 {
            t
        } else {
            smart = super::typography::smarten(t, self.text.value.chars().next_back());
            smart.as_str()
        };
        self.out.escape(t, false);
        if self.exceeded() {
            return;
        }
        if let Some(reading) = &mut self.reading {
            reading.note_text(t);
        }
        if self.in_pre {
            self.text.push_str(t);
        } else {
            for w in t.split_whitespace() {
                if !self.text.value.is_empty() && !self.text.value.ends_with([' ', '\n']) {
                    self.text.push(' ');
                }
                self.text.push_str(w);
                if self.text.exceeded {
                    break;
                }
            }
        }
    }

    /// A formula: an image once it is typeset, its TeX source in the meantime.
    fn math(&mut self, tex: &str, mode: MathMode) {
        self.text_break();
        self.text.push_str(tex);
        self.text.push(' ');
        if self.exceeded() {
            return;
        }
        let display = mode == MathMode::Display;
        let formula = if self.images {
            let name = self.note_asset(&math::math_url(tex, mode));
            match self.assets.get(&name) {
                Some(AssetState::Formula { file, width_em, depth_em }) => Some((file.clone(), *width_em, *depth_em)),
                _ => None,
            }
        } else {
            None
        };
        match formula {
            Some((file, w, d)) => {
                let (class, style) = if display {
                    ("inoink-math-display", format!("display:block;width:{w:.3}em"))
                } else {
                    ("inoink-math", format!("display:inline;width:{w:.3}em;vertical-align:-{d:.3}em"))
                };
                self.out.push_str(&format!("<img class=\"{class}\" src=\"assets/"));
                self.out.escape(&file, true);
                self.out.push_str("\" alt=\"");
                self.out.escape(tex, true);
                self.out.push_str(&format!("\" style=\"{style}\"/>"));
            }
            None => {
                if display {
                    self.out.push_str("<br/>");
                }
                self.out.push_str("<code class=\"inoink-tex\">");
                self.out.escape(tex, false);
                self.out.push_str("</code>");
                if display {
                    self.out.push_str("<br/>");
                }
            }
        }
    }

    fn mathml(&mut self, node: &Handle, display: bool) {
        match math::tex_source(node).filter(|t| !t.trim().is_empty()) {
            Some(t) => self.math(t.trim(), if display { MathMode::Display } else { MathMode::Inline }),
            None => self.mathml_text(node, 0),
        }
    }

    /// Linear fallback for MathML that cannot be converted to TeX: nothing is dropped.
    fn mathml_text(&mut self, node: &Handle, depth: usize) {
        if depth > MAX_DEPTH || self.exceeded() {
            return;
        }
        match &node.data {
            NodeData::Text { contents } => {
                let t = contents.borrow().to_string();
                self.emit_text(&t);
            }
            NodeData::Element { .. } => {
                let n = tag(node).unwrap_or_default();
                let kids: Vec<Handle> =
                    node.children.borrow().iter().filter(|c| matches!(c.data, NodeData::Element { .. })).cloned().collect();
                match n.as_str() {
                    "annotation" | "annotation-xml" => {}
                    "msup" if kids.len() == 2 => {
                        self.mathml_text(&kids[0], depth + 1);
                        self.out.push_str("<sup>");
                        self.mathml_text(&kids[1], depth + 1);
                        self.out.push_str("</sup>");
                    }
                    "msub" if kids.len() == 2 => {
                        self.mathml_text(&kids[0], depth + 1);
                        self.out.push_str("<sub>");
                        self.mathml_text(&kids[1], depth + 1);
                        self.out.push_str("</sub>");
                    }
                    "mfrac" if kids.len() == 2 => {
                        self.out.push('(');
                        self.mathml_text(&kids[0], depth + 1);
                        self.out.push_str(")/(");
                        self.mathml_text(&kids[1], depth + 1);
                        self.out.push(')');
                    }
                    "msqrt" => {
                        self.out.push_str("\u{221a}(");
                        self.children_with(node, depth, Self::mathml_text);
                        self.out.push(')');
                    }
                    _ => self.children_with(node, depth, Self::mathml_text),
                }
            }
            _ => {}
        }
    }

    fn children_with(&mut self, node: &Handle, depth: usize, f: fn(&mut Self, &Handle, usize)) {
        for k in node.children.borrow().iter() {
            if self.exceeded() {
                break;
            }
            f(self, k, depth + 1);
        }
    }

    fn walk(&mut self, node: &Handle, depth: usize, picture: Option<&str>) {
        if depth > MAX_DEPTH || self.exceeded() {
            return;
        }
        match &node.data {
            NodeData::Text { contents } => {
                let t = contents.borrow();
                if !self.in_pre && self.in_code == 0 {
                    for seg in math::tex_segments(&t) {
                        match seg {
                            math::TexSegment::Text(x) => self.emit_text(x),
                            math::TexSegment::Math(tex, mode) => self.math(tex, mode),
                        }
                        if self.exceeded() {
                            break;
                        }
                    }
                } else {
                    self.emit_text(&t);
                }
            }
            NodeData::Element { .. } => {
                let name = tag(node).unwrap_or_default();
                let n = name.as_str();
                if n == "script" && attr(node, "type").is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("math/tex")) {
                    let ty = attr(node, "type").unwrap_or_default().to_ascii_lowercase();
                    let tex = text_content(node);
                    if self.images && !tex.trim().is_empty() {
                        self.math(tex.trim(), if ty.contains("mode=display") { MathMode::Display } else { MathMode::Inline });
                    }
                    return;
                }
                if n == "mjx-container" {
                    if let Some(m) = first_descendant(node, "math") {
                        self.mathml(&m, attr(node, "display").as_deref() == Some("true"));
                    }
                    return;
                }
                if has_class(node, "katex-display") {
                    if let Some(m) = first_descendant(node, "math") {
                        self.mathml(&m, true);
                    }
                    return;
                }
                if has_class(node, "katex") {
                    if let Some(m) = first_descendant(node, "math") {
                        self.mathml(&m, attr(&m, "display").as_deref() == Some("block"));
                    }
                    return;
                }
                if SKIP_MATH_CLASSES.iter().any(|c| has_class(node, c)) {
                    return;
                }
                if n == "img" && class_starts_with(node, "mwe-math-fallback-image") {
                    return;
                }
                if n == "math" {
                    self.mathml(node, attr(node, "display").as_deref() == Some("block"));
                    return;
                }
                if DROP_WITH_CONTENT.contains(&n) {
                    return;
                }
                match n {
                    "img" => self.image(node, picture),
                    "br" => {
                        self.out.push_str("<br/>");
                        self.text.push('\n');
                    }
                    "hr" => {
                        self.out.push_str("<hr/>");
                        self.text_break();
                    }
                    "a" => {
                        let href = attr(node, "href");
                        let safe = href.as_deref().and_then(|h| {
                            let h = h.trim();
                            if let Some(frag) = h.strip_prefix('#') {
                                safe_id(frag).map(|f| format!("#{f}"))
                            } else if self.limits.is_none_or(|l| l.external_links) {
                                self.resolve(h).map(|u| u.into())
                            } else {
                                None
                            }
                        });
                        if let Some(h) = &safe {
                            self.out.push_str("<a href=\"");
                            self.out.escape(h, true);
                            self.out.push_str("\">");
                        }
                        if let Some(reading) = &mut self.reading {
                            reading.link_depth += 1;
                        }
                        self.children(node, depth);
                        if let Some(reading) = &mut self.reading {
                            reading.link_depth -= 1;
                        }
                        if safe.is_some() {
                            self.out.push_str("</a>");
                        }
                    }
                    "figcaption" => {
                        self.out.push_str("<p class=\"inoink-caption\">");
                        self.children(node, depth);
                        self.out.push_str("</p>");
                        self.text_break();
                    }
                    "td" | "th" => {
                        self.out.push('<');
                        self.out.push_str(n);
                        for k in ["colspan", "rowspan"] {
                            if let Some(v) = attr(node, k).and_then(|v| v.trim().parse::<u32>().ok()) {
                                if (1..=100).contains(&v) {
                                    self.out.push_str(&format!(" {k}=\"{v}\""));
                                }
                            }
                        }
                        self.out.push('>');
                        self.children(node, depth);
                        self.out.push_str("</");
                        self.out.push_str(n);
                        self.out.push('>');
                        self.text.push(' ');
                    }
                    "pre" => {
                        let prev = self.in_pre;
                        self.in_pre = true;
                        self.simple(node, "pre", depth);
                        self.in_pre = prev;
                    }
                    _ if BLOCK_TO_DIV.contains(&n) => {
                        self.simple(node, "div", depth);
                    }
                    "code" | "kbd" | "samp" | "tt" => {
                        self.in_code += 1;
                        self.simple(node, n, depth);
                        self.in_code -= 1;
                    }
                    _ if PASS_THROUGH.contains(&n) => {
                        self.simple(node, n, depth);
                    }
                    _ => {
                        if let Some((_, to)) = INLINE_RENAME.iter().find(|(from, _)| *from == n) {
                            self.simple(node, to, depth);
                        } else {
                            // Unknown element: drop the tag, keep the content.
                            self.children(node, depth);
                        }
                    }
                }
            }
            NodeData::Document => self.children(node, depth),
            _ => {}
        }
    }

    fn simple(&mut self, node: &Handle, name: &str, depth: usize) {
        let block = !matches!(
            name,
            "em" | "strong"
                | "b"
                | "i"
                | "u"
                | "s"
                | "del"
                | "ins"
                | "sub"
                | "sup"
                | "small"
                | "mark"
                | "cite"
                | "abbr"
                | "q"
                | "kbd"
                | "samp"
                | "var"
                | "code"
                | "time"
                | "tt"
                | "big"
                | "span"
        );
        if block {
            self.text_break();
        }
        self.out.push('<');
        self.out.push_str(name);
        if let Some(id) = attr(node, "id").and_then(|i| safe_id(&i)) {
            self.out.push_str(" id=\"");
            self.out.escape(&id, true);
            self.out.push('"');
        }
        self.out.push('>');
        self.children(node, depth);
        self.out.push_str("</");
        self.out.push_str(name);
        self.out.push('>');
        if block {
            self.text_break();
        }
    }

    fn children(&mut self, node: &Handle, depth: usize) {
        if depth >= MAX_DEPTH || self.exceeded() {
            return;
        }
        // Select the picture sibling source once and borrow it from each direct child.
        let picture = if self.images && tag(node).as_deref() == Some("picture") { picture_source(node) } else { None };
        for k in node.children.borrow().iter() {
            self.walk(k, depth + 1, picture.as_deref());
            if self.exceeded() {
                break;
            }
        }
    }
}

/// The DOM must outlive every handle into it (dropping it clears the tree).
pub(crate) fn parse(html: &str) -> RcDom {
    let ctx = QualName::new(None, ns!(html), local_name!("div"));
    parse_fragment(RcDom::default(), ParseOpts::default(), ctx, vec![], false).one(html)
}

/// Sanitizes a fragment (a comment) without images. Returns (XHTML fragment, plain text).
pub fn sanitize_fragment(raw: &str, base_url: Option<&str>) -> (String, String) {
    let base = base_url.and_then(|b| Url::parse(b).ok());
    let raw = if raw.len() > MAX_HTML { &raw[..raw.floor_char_boundary(MAX_HTML)] } else { raw };
    let dom = parse(raw);
    let root = dom.document.children.borrow().first().cloned().unwrap_or_else(|| dom.document.clone());
    let assets = AssetMap::new();
    let mut cx = Ctx {
        base,
        assets: &assets,
        out: Output::new(usize::MAX),
        text: Output::new(usize::MAX),
        reading: None,
        limits: None,
        url_work_left: 0,
        refs: Vec::new(),
        seen_refs: HashSet::new(),
        max_refs: 0,
        placeholders: 0,
        in_pre: false,
        in_code: 0,
        images: false,
        retry_images: false,
    };
    cx.children(&root, 0);
    (cx.out.value, cx.text.value)
}

/// A complete XHTML document. `lang` (an ISO 639-1 code) picks the hyphenation patterns.
pub fn document(title: &str, meta: &str, body: &str, lang: Option<&str>) -> String {
    wrap_document(title, meta, body, lang, usize::MAX).expect("unlimited document")
}

fn wrap_document(title: &str, meta: &str, body: &str, lang: Option<&str>, limit: usize) -> Option<String> {
    let mut html = Output::new(limit);
    html.value.reserve(body.len().saturating_add(512).min(limit));
    html.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"");
    if let Some(l) = lang {
        html.push_str(" xml:lang=\"");
        html.escape(l, true);
        html.push('"');
    }
    html.push_str("><head><title>");
    html.escape(title, true);
    html.push_str("</title></head><body><h1>");
    html.escape(title, true);
    html.push_str("</h1><p class=\"inoink-meta\">");
    html.escape(meta, true);
    html.push_str("</p><hr/>");
    html.push_str(body);
    html.push_str("</body></html>\n");
    (!html.exceeded).then_some(html.value)
}

/// Sanitizes `raw` and wraps it in a complete XHTML document. `assets` says which images are
/// already downloaded; the rest become retryable placeholders.
pub fn prepare_article(raw: &str, base_url: Option<&str>, meta: &ArticleMeta, assets: &AssetMap) -> PreparedArticle {
    prepare(raw, base_url, meta, assets, true, usize::MAX, None).expect("unlimited article output").0
}

/// Prepare an article without truncating it or exceeding the specified budgets.
pub fn prepare_article_bounded(
    raw: &str,
    base_url: Option<&str>,
    meta: &ArticleMeta,
    assets: &AssetMap,
    limits: PreparationLimits,
) -> Option<PreparedArticle> {
    prepare(raw, base_url, meta, assets, true, usize::MAX, Some(limits)).map(|(article, _)| article)
}

/// Prepare an ephemeral linked page without article-specific image retry links, collecting at
/// most the first eight distinct assets. Returns `None` if preparation exceeds its size or URL work limit.
pub fn prepare_reading_page(raw: &str, base_url: &str, meta: &ArticleMeta, assets: &AssetMap) -> Option<PreparedArticle> {
    prepare_reading_page_with_limit(raw, base_url, meta, assets, MAX_READING_ASSETS).map(|(article, _)| article)
}

pub(crate) fn prepare_reading_page_with_limit(
    raw: &str,
    base_url: &str,
    meta: &ArticleMeta,
    assets: &AssetMap,
    max_refs: usize,
) -> Option<(PreparedArticle, usize)> {
    prepare(
        raw,
        Some(base_url),
        meta,
        assets,
        false,
        max_refs,
        Some(PreparationLimits {
            max_input_bytes: MAX_READING_HTML,
            max_output_bytes: MAX_READING_HTML,
            max_url_bytes: MAX_READING_URL_BYTES,
            max_url_work: MAX_READING_URL_WORK,
            external_links: true,
        }),
    )
}

fn prepare(
    raw: &str,
    base_url: Option<&str>,
    meta: &ArticleMeta,
    assets: &AssetMap,
    retry_images: bool,
    max_refs: usize,
    limits: Option<PreparationLimits>,
) -> Option<(PreparedArticle, usize)> {
    let reading = !retry_images;
    let limit = limits.map_or(usize::MAX, |l| l.max_output_bytes);
    if limits.is_some_and(|l| raw.len() > l.max_input_bytes || base_url.is_some_and(|b| b.len() > l.max_url_bytes)) {
        return None;
    }
    let base = base_url.and_then(|b| Url::parse(b).ok());
    if limits.is_some_and(|l| base.as_ref().is_some_and(|b| b.as_str().len() > l.max_url_bytes)) {
        return None;
    }
    if limits.is_some() && raw.len() > MAX_HTML {
        return None;
    }
    let raw = if raw.len() > MAX_HTML { &raw[..raw.floor_char_boundary(MAX_HTML)] } else { raw };
    let mut cx = Ctx {
        base,
        assets,
        out: Output::new(limit),
        text: Output::new(limit),
        reading: reading.then_some(ReadingLimits { link_depth: 0, prose_chars: 0 }),
        limits,
        url_work_left: limits.map_or(0, |l| l.max_url_work),
        refs: Vec::new(),
        seen_refs: HashSet::new(),
        max_refs,
        placeholders: 0,
        in_pre: false,
        in_code: 0,
        images: true,
        retry_images,
    };
    {
        let dom = if limits.is_some() { super::reading_html::parse(raw, true).ok()? } else { parse(raw) };
        // The fragment parser wraps content in an <html> element under the document.
        let root = dom.document.children.borrow().first().cloned().unwrap_or_else(|| dom.document.clone());
        cx.children(&root, 0);
    }
    if cx.exceeded() {
        return None;
    }

    if limits.is_some_and(|l| {
        [meta.title.as_str(), meta.source.as_str(), meta.author.as_str(), meta.date.as_str()]
            .iter()
            .fold(0usize, |n, s| n.saturating_add(s.len()))
            > l.max_output_bytes
    }) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for p in [meta.source.as_str(), meta.author.as_str(), meta.date.as_str()] {
        if !p.trim().is_empty() {
            parts.push(p.trim());
        }
    }
    let mut body = cx.out;
    if let Some(label) = &meta.discussion {
        body.push_str("<p class=\"inoink-switch\"><a href=\"");
        body.push_str(super::discussion::COMMENTS_SCHEME);
        body.push_str("\">");
        body.escape(label, true);
        body.push_str("</a></p>");
    }
    if body.exceeded {
        return None;
    }
    let lang = super::typography::detect_language(&cx.text.value);
    let html = wrap_document(&meta.title, &parts.join(" \u{b7} "), &body.value, lang, limit)?;
    let article = PreparedArticle { html, text: cx.text.value.trim().to_string(), assets: cx.refs, placeholders: cx.placeholders };
    Some((article, cx.reading.map_or(0, |r| r.prose_chars)))
}
