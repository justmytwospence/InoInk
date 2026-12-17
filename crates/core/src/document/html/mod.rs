pub mod dom;
pub mod xml;
pub mod css;
pub mod parse;
pub mod style;
pub mod layout;
pub mod engine;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use fxhash::FxHashMap;
use anyhow::Error;
use crate::framebuffer::Pixmap;
use crate::helpers::{Normalize, decode_entities};
use crate::document::{Document, Location, TextLocation, TocEntry, BoundedText};
use crate::unit::pt_to_px;
use crate::geom::{Boundary, Edge, CycleDir};
use self::dom::{XmlTree, NodeRef};
use self::layout::{RootData, StyleData, DrawState, LoopContext};
use self::layout::{DrawCommand, TextCommand, ImageCommand, TextAlign};
use self::engine::{Page, Engine, ResourceFetcher};
use self::style::StyleSheet;
use self::css::CssParser;
use self::xml::XmlParser;

const VIEWER_STYLESHEET: &str = "css/html.css";
const USER_STYLESHEET: &str = "css/html-user.css";

type UriCache = FxHashMap<String, usize>;

pub struct HtmlDocument {
    text: String,
    content: XmlTree,
    engine: Engine,
    pages: Vec<Page>,
    resources: HtmlResources,
    size: usize,
    viewer_stylesheet: PathBuf,
    user_stylesheet: PathBuf,
    ignore_document_css: bool,
    /// Extra space above the text on every page, kept across margin changes (the running header).
    top_reserve: i32,
}

impl ResourceFetcher for PathBuf {
    /// Reads a resource strictly inside the document root: absolute paths, `..` and symlinks
    /// that leave the root are refused.
    fn fetch(&mut self, name: &str) -> Result<Vec<u8>, Error> {
        use std::path::Component;
        let rel = Path::new(name);
        if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir)) {
            return Err(anyhow::format_err!("resource outside the document root"));
        }
        let root = fs::canonicalize(&*self)?;
        let full = fs::canonicalize(root.join(rel))?;
        if !full.starts_with(&root) {
            return Err(anyhow::format_err!("resource outside the document root"));
        }
        let mut file = File::open(full)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        Ok(buf)
    }
}

enum HtmlResources {
    Files(PathBuf),
    Memory(Arc<BTreeMap<String, Vec<u8>>>),
}

impl ResourceFetcher for HtmlResources {
    fn fetch(&mut self, name: &str) -> Result<Vec<u8>, Error> {
        match self {
            HtmlResources::Files(root) => root.fetch(name),
            HtmlResources::Memory(assets) => {
                use std::path::Component;
                let path = Path::new(name);
                let scheme = name.split_once(':').is_some_and(|(prefix, _)| {
                    let mut chars = prefix.chars();
                    chars.next().is_some_and(|c| c.is_ascii_alphabetic()) &&
                        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                });
                if scheme || path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir)) {
                    return Err(anyhow::format_err!("invalid memory resource path"));
                }
                assets.get(name).cloned().ok_or_else(|| anyhow::format_err!("memory resource not found"))
            },
        }
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    #[test]
    fn memory_resources_accept_only_safe_exact_keys() {
        let mut assets = BTreeMap::new();
        for key in ["assets/a.png", "../secret", "/absolute", "https://example.com/a", "data:image/png"] {
            assets.insert(key.to_string(), key.as_bytes().to_vec());
        }
        let mut resources = HtmlResources::Memory(Arc::new(assets));
        assert_eq!(resources.fetch("assets/a.png").unwrap(), b"assets/a.png");
        for key in ["../secret", "/absolute", "https://example.com/a", "data:image/png", "assets/../secret", "assets/./a.png", "missing"] {
            assert!(resources.fetch(key).is_err(), "{key}");
        }
    }
}

unsafe impl Send for HtmlDocument {}
unsafe impl Sync for HtmlDocument {}

impl HtmlDocument {
    pub fn new<P: AsRef<Path>>(path: P) -> Result<HtmlDocument, Error> {
        let mut file = File::open(&path)?;
        let size = file.metadata()?.len() as usize;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut content = XmlParser::new(&text).parse();
        content.wrap_lost_inlines();
        let parent = path.as_ref().parent().unwrap_or_else(|| Path::new(""));

        Ok(HtmlDocument {
            text,
            content,
            engine: Engine::new(),
            pages: Vec::new(),
            top_reserve: 0,
            resources: HtmlResources::Files(parent.to_path_buf()),
            size,
            viewer_stylesheet: PathBuf::from(VIEWER_STYLESHEET),
            user_stylesheet: PathBuf::from(USER_STYLESHEET),
            ignore_document_css: false,
        })
    }

    /// The first few downloaded pictures of a cached article, in reading order: `assets/...`
    /// sources of `img` elements, formulas left out. Nothing is read or laid out.
    pub fn cover_image_sources(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for node in self.content.root().descendants() {
            if node.tag_name() != Some("img") {
                continue;
            }
            let formula = node.attribute("class").is_some_and(|c| c.split_whitespace().any(|t| t == "inoink-math" || t == "inoink-math-display"));
            match node.attribute("src") {
                Some(src) if !formula && src.starts_with("assets/") && !out.iter().any(|s| s == src) => out.push(src.to_string()),
                _ => {}
            }
            if out.len() == 4 {
                break;
            }
        }
        out
    }

    pub fn new_from_memory(text: &str) -> HtmlDocument {
        Self::from_memory_with_resources(text, HtmlResources::Files(PathBuf::default()))
    }

    pub fn new_from_memory_with_assets(text: &str, assets: Arc<BTreeMap<String, Vec<u8>>>) -> HtmlDocument {
        Self::from_memory_with_resources(text, HtmlResources::Memory(assets))
    }

    fn from_memory_with_resources(text: &str, resources: HtmlResources) -> HtmlDocument {
        let size = text.len();
        let mut content = XmlParser::new(text).parse();
        content.wrap_lost_inlines();

        HtmlDocument {
            text: text.to_string(),
            content,
            engine: Engine::new(),
            pages: Vec::new(),
            top_reserve: 0,
            resources,
            size,
            viewer_stylesheet: PathBuf::from(VIEWER_STYLESHEET),
            user_stylesheet: PathBuf::from(USER_STYLESHEET),
            ignore_document_css: false,
        }
    }

    pub fn update(&mut self, text: &str) {
        self.size = text.len();
        self.content = XmlParser::new(text).parse();
        self.content.wrap_lost_inlines();
        self.text = text.to_string();
        self.pages.clear();
    }

    /// Keeps `px` more space above the text on every page but the first than the margin gives,
    /// also after the margin changes.
    pub fn set_top_reserve(&mut self, px: i32) {
        let mut m = self.engine.margin;
        m.top += px - self.top_reserve;
        self.top_reserve = px;
        self.engine.set_margin(&m);
        self.pages.clear();
    }

    pub fn set_margin(&mut self, margin: &Edge) {
        self.engine.set_margin(margin);
        self.pages.clear();
    }

    pub fn set_font_size(&mut self, font_size: f32) {
        self.engine.set_font_size(font_size);
        self.pages.clear();
    }

    pub fn set_viewer_stylesheet<P: AsRef<Path>>(&mut self, path: P) {
        self.viewer_stylesheet = path.as_ref().to_path_buf();
        self.pages.clear();
    }

    pub fn set_user_stylesheet<P: AsRef<Path>>(&mut self, path: P) {
        self.user_stylesheet = path.as_ref().to_path_buf();
        self.pages.clear();
    }

    #[inline]
    fn page_index(&mut self, offset: usize) -> Option<usize> {
        if self.pages.is_empty() {
            self.pages = self.build_pages();
        }
        if self.pages.len() < 2 || self.pages[1].first().map(|dc| offset < dc.offset()) == Some(true) {
            return Some(0);
        } else if self.pages[self.pages.len() - 1].first().map(|dc| offset >= dc.offset()) == Some(true) {
            return Some(self.pages.len() - 1);
        } else {
            for i in 1..self.pages.len()-1 {
                if self.pages[i].first().map(|dc| offset >= dc.offset()) == Some(true) &&
                   self.pages[i+1].first().map(|dc| offset < dc.offset()) == Some(true) {
                    return Some(i);
                }
            }
        }
        None
    }

    fn resolve_link(&mut self, uri: &str, cache: &mut UriCache) -> Option<usize> {
        let frag_index = uri.find('#')?;
        let name = &uri[..frag_index];
        let content = self.content.clone();
        self.cache_uris(content.root(), name, cache);
        cache.get(uri).cloned()
    }

    fn cache_uris(&mut self, node: NodeRef, name: &str, cache: &mut UriCache) {
        if let Some(id) = node.attribute("id") {
            cache.insert(format!("{}#{}", name, id), node.offset());
        }
        for child in node.children() {
            self.cache_uris(child, name, cache);
        }
    }

    fn build_pages(&mut self) -> Vec<Page> {
        let mut stylesheet = StyleSheet::new();
        let spine_dir = PathBuf::default();

        if let Ok(text) = fs::read_to_string(&self.viewer_stylesheet) {
            let mut css = CssParser::new(&text).parse();
            stylesheet.append(&mut css, true);
        }

        if let Ok(text) = fs::read_to_string(&self.user_stylesheet) {
            let mut css = CssParser::new(&text).parse();
            stylesheet.append(&mut css, true);
        }

        if !self.ignore_document_css {
            let mut inner_css = StyleSheet::new();

            if let Some(head) = self.content.root().find("head") {
                for child in head.children() {
                    if child.tag_name() == Some("link") && child.attribute("rel") == Some("stylesheet") {
                        if let Some(href) = child.attribute("href") {
                            if let Some(name) = spine_dir.join(href).normalize().to_str() {
                                if let Ok(buf) = self.resources.fetch(name) {
                                    if let Ok(text) = String::from_utf8(buf) {
                                        let mut css = CssParser::new(&text).parse();
                                        inner_css.append(&mut css, false);
                                    }
                                }
                            }
                        }
                    } else if child.tag_name() == Some("style") && child.attribute("type") == Some("text/css") {
                        let mut css = CssParser::new(&child.text()).parse();
                        inner_css.append(&mut css, false);
                    }
                }
            }

            stylesheet.append(&mut inner_css, true);
        }

        let mut pages = Vec::new();

        let mut rect = self.engine.rect();
        rect.shrink(&self.engine.margin);

        let language = self.content.root()
                           .find("html")
                           .and_then(|html| html.attribute("xml:lang"))
                           .map(String::from);

        let style = StyleData {
            language,
            font_size: self.engine.font_size,
            line_height: pt_to_px(self.engine.line_height * self.engine.font_size, self.engine.dpi).round() as i32,
            text_align: self.engine.text_align,
            start_x: rect.min.x,
            end_x: rect.max.x,
            width: rect.max.x - rect.min.x,
            .. Default::default()
        };

        let loop_context = LoopContext::default();
        // The first page shows no running title, so its text starts at the plain margin.
        let mut draw_state = DrawState {
            position: rect.min - pt!(0, self.top_reserve),
            .. Default::default()
        };

        let root_data = RootData {
            start_offset: 0,
            spine_dir,
            rect,
        };

        pages.push(Vec::new());

        self.engine.build_display_list(self.content.root(), &style, &loop_context, &stylesheet, &root_data, &mut self.resources, &mut draw_state, &mut pages);

        pages.retain(|page| !page.is_empty());

        if pages.is_empty() {
            pages.push(vec![DrawCommand::Marker(self.content.root().offset())]);
        }

        pages
    }

    pub fn categories(&self) -> Option<String> {
        None
    }

    pub fn description(&self) -> Option<String> {
        self.metadata("description")
    }

    pub fn language(&self) -> Option<String> {
        self.content.root()
            .find("html")
            .and_then(|html| html.attribute("xml:lang"))
            .map(String::from)
    }

    pub fn year(&self) -> Option<String> {
        self.metadata("date").map(|s| s.chars().take(4).collect())
    }
}

impl Document for HtmlDocument {
    #[inline]
    fn dims(&self, _index: usize) -> Option<(f32, f32)> {
        Some((self.engine.dims.0 as f32, self.engine.dims.1 as f32))
    }

    fn pages_count(&self) -> usize {
        self.size
    }

    fn page_position(&mut self, offset: usize) -> Option<(usize, usize)> {
        self.engine.load_fonts();
        let index = self.page_index(offset)?;
        Some((index, self.pages.len()))
    }

    /// The headings (`h1` to `h4`), nested by level: articles have no other table of contents.
    fn toc(&mut self) -> Option<Vec<TocEntry>> {
        let toc = heading_toc(self.content.root());
        (!toc.is_empty()).then_some(toc)
    }

    fn chapter<'a>(&mut self, _offset: usize, _toc: &'a [TocEntry]) -> Option<(&'a TocEntry, f32)> {
        None
    }

    fn chapter_relative<'a>(&mut self, _offset: usize, _dir: CycleDir, _toc: &'a [TocEntry]) -> Option<&'a TocEntry> {
        None
    }

    fn resolve_location(&mut self, loc: Location) -> Option<usize> {
        self.engine.load_fonts();

        match loc {
            Location::Exact(offset) => {
                let page_index = self.page_index(offset)?;
                self.pages[page_index].first()
                    .map(DrawCommand::offset)
            },
            Location::Previous(offset) => {
                let page_index = self.page_index(offset)?;
                if page_index > 0 {
                    self.pages[page_index-1].first().map(DrawCommand::offset)
                } else {
                    None
                }
            },
            Location::Next(offset) => {
                let page_index = self.page_index(offset)?;
                if page_index < self.pages.len() - 1 {
                    self.pages[page_index+1].first().map(DrawCommand::offset)
                } else {
                    None
                }
            },
            Location::LocalUri(_, ref uri) | Location::Uri(ref  uri) => {
                let mut cache = FxHashMap::default();
                self.resolve_link(uri, &mut cache)
            },
        }
    }

    fn words(&mut self, loc: Location) -> Option<(Vec<BoundedText>, usize)> {
        let offset = self.resolve_location(loc)?;
        let page_index = self.page_index(offset)?;

        Some((self.pages[page_index].iter().filter_map(|dc| {
            match dc {
                DrawCommand::Text(TextCommand { text, rect, offset, .. }) => {
                    Some(BoundedText {
                        text: text.clone(),
                        rect: (*rect).into(),
                        location: TextLocation::Dynamic(*offset),
                    })
                },
                _ => None,
            }
        }).collect(), offset))
    }

    fn lines(&mut self, _loc: Location) -> Option<(Vec<BoundedText>, usize)> {
        None
    }

    fn images(&mut self, loc: Location) -> Option<(Vec<Boundary>, usize)> {
        let offset = self.resolve_location(loc)?;
        let page_index = self.page_index(offset)?;

        Some((self.pages[page_index].iter().filter_map(|dc| {
            match dc {
                DrawCommand::Image(ImageCommand { rect, .. }) => Some((*rect).into()),
                _ => None,
            }
        }).collect(), offset))
    }

    fn image_sources(&mut self, loc: Location) -> Option<(Vec<BoundedText>, usize)> {
        let offset = self.resolve_location(loc)?;
        let page_index = self.page_index(offset)?;

        Some((self.pages[page_index].iter().filter_map(|dc| {
            match dc {
                DrawCommand::Image(ImageCommand { path, rect, offset, .. }) if !path.is_empty() => {
                    Some(BoundedText {
                        text: path.clone(),
                        rect: (*rect).into(),
                        location: TextLocation::Dynamic(*offset),
                    })
                },
                _ => None,
            }
        }).collect(), offset))
    }

    fn links(&mut self, loc: Location) -> Option<(Vec<BoundedText>, usize)> {
        let offset = self.resolve_location(loc)?;
        let page_index = self.page_index(offset)?;

        Some((self.pages[page_index].iter().filter_map(|dc| {
            match dc {
                DrawCommand::Text(TextCommand { uri, rect, offset, .. }) |
                DrawCommand::Image(ImageCommand { uri, rect, offset, .. }) if uri.is_some() => {
                    Some(BoundedText {
                        text: uri.clone().unwrap(),
                        rect: (*rect).into(),
                        location: TextLocation::Dynamic(*offset),
                    })
                },
                _ => None,
            }
        }).collect(), offset))
    }

    fn pixmap(&mut self, loc: Location, scale: f32, samples: usize) -> Option<(Pixmap, usize)> {
        let offset = self.resolve_location(loc)?;
        let page_index = self.page_index(offset)?;
        let page = self.pages[page_index].clone();
        let pixmap = self.engine.render_page(&page, scale, samples, &mut self.resources)?;

        Some((pixmap, offset))
    }

    fn layout(&mut self, width: u32, height: u32, font_size: f32, dpi: u16) {
        self.engine.layout(width, height, font_size, dpi);
        self.pages.clear();
    }

    fn set_text_align(&mut self, text_align: TextAlign) {
        self.engine.set_text_align(text_align);
        self.pages.clear();
    }

    fn set_font_family(&mut self, family_name: &str, search_path: &str) {
        self.engine.set_font_family(family_name, search_path);
        self.pages.clear();
    }

    fn set_margin_width(&mut self, width: i32) {
        self.engine.set_margin_width(width);
        if self.top_reserve != 0 {
            let mut m = self.engine.margin;
            m.top += self.top_reserve;
            self.engine.set_margin(&m);
        }
        self.pages.clear();
    }

    fn set_line_height(&mut self, line_height: f32) {
        self.engine.set_line_height(line_height);
        self.pages.clear();
    }

    fn set_hyphen_penalty(&mut self, hyphen_penalty: i32) {
        self.engine.set_hyphen_penalty(hyphen_penalty);
        self.pages.clear();
    }

    fn set_stretch_tolerance(&mut self, stretch_tolerance: f32) {
        self.engine.set_stretch_tolerance(stretch_tolerance);
        self.pages.clear();
    }

    fn set_ignore_document_css(&mut self, ignore: bool) {
        self.ignore_document_css = ignore;
        self.pages.clear();
    }

    fn title(&self) -> Option<String> {
        self.content.root()
            .find("head")
            .and_then(|head| head.children().find(|child| child.tag_name() == Some("title")))
            .map(|child| decode_entities(&child.text()).into_owned())
    }

    fn author(&self) -> Option<String> {
        self.metadata("author")
    }

    fn metadata(&self, key: &str) -> Option<String> {
        self.content.root()
            .find("head")
            .and_then(|head| head.children().find(|child| child.tag_name() == Some("meta") && child.attribute("name") == Some(key)))
            .and_then(|child| child.attribute("content").map(|s| decode_entities(s).into_owned()))
    }

    fn save(&self, path: &str) -> Result<(), Error> {
        let mut file = File::create(path)?;
        file.write_all(self.text.as_bytes())
            .map_err(Into::into)
    }

    fn is_reflowable(&self) -> bool {
        true
    }

    fn has_synthetic_page_numbers(&self) -> bool {
        true
    }
}

/// The headings under `root` as a table of contents, nested by level. Each entry points at the
/// heading's first text, so a heading that starts a page resolves to that page.
pub fn heading_toc(root: NodeRef) -> Vec<TocEntry> {
    let mut flat: Vec<(u8, String, usize)> = Vec::new();
    for node in root.descendants() {
        let level = match node.tag_name() {
            Some("h1") => 1,
            Some("h2") => 2,
            Some("h3") => 3,
            Some("h4") => 4,
            _ => continue,
        };
        let title = decode_entities(&node.text()).split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            continue;
        }
        let offset = node.descendants().find(|d| matches!(d.data(), dom::NodeData::Text(..))).map_or(node.offset(), |d| d.offset());
        flat.push((level, title, offset));
    }
    fn take(flat: &[(u8, String, usize)], pos: &mut usize, parent: u8) -> Vec<TocEntry> {
        let mut out = Vec::new();
        while *pos < flat.len() && flat[*pos].0 > parent {
            let (level, ref title, offset) = flat[*pos];
            let index = *pos;
            *pos += 1;
            let children = take(flat, pos, level);
            out.push(TocEntry { title: title.clone(), location: Location::Exact(offset), index, children });
        }
        out
    }
    take(&flat, &mut 0, 0)
}
