//! Offline, single-article EPUB export. No network access or cache publication occurs here.
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::sync::Mutex;

use inoink::cache::Cache;
use inoink::content::{prepare_article_bounded, AssetMap};
use inoink::error::{Error, Result};
use inoink::model::ArticleId;
use inoink::store::Store;
use inoink::util::sha256_hex;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use zip::write::SimpleFileOptions;

const TEXT_LIMIT: usize = 16 * 1024 * 1024;
const ASSET_LIMIT: usize = 32 * 1024 * 1024;
const ZIP_LIMIT: usize = 50 * 1024 * 1024;
// Callers assembling a book hold this once across all chapter loads and packaging.
pub(crate) static EXPORT: Mutex<()> = Mutex::new(());

pub(crate) struct Chapter {
    pub(crate) id: ArticleId,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) lang: String,
    pub(crate) modified: i64,
    pub(crate) xhtml: Vec<u8>,
    pub(crate) assets: BTreeMap<String, Vec<u8>>,
}

pub(crate) struct Publication {
    pub(crate) identifier: String,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) lang: String,
    pub(crate) modified: i64,
    pub(crate) spine: Vec<SpineItem>,
    pub(crate) assets: BTreeMap<String, Vec<u8>>,
}

pub(crate) struct SpineItem {
    pub(crate) path: String,
    pub(crate) label: String,
    pub(crate) xhtml: Vec<u8>,
}

fn invalid(message: &str) -> Error {
    Error::InvalidRequest(message.into())
}
fn io_error(e: impl std::fmt::Display) -> Error {
    Error::Io(e.to_string())
}
fn too_large() -> Error {
    Error::Unsupported("export too large".into())
}

// Reject symlinks in every component below the cache root and bound the actual read,
// not just the length returned by metadata.
fn read_file(root: &Path, relative: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::ffi::CString;
    use std::io::{Error as IoError, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Component;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)?;
    let parts: Vec<_> = relative.components().collect();
    if parts.is_empty() {
        return Err(IoError::new(ErrorKind::InvalidInput, "empty path"));
    }
    for (i, part) in parts.iter().enumerate() {
        let Component::Normal(part) = part else {
            return Err(IoError::new(ErrorKind::InvalidInput, "unsafe path"));
        };
        let name = CString::new(part.as_bytes())
            .map_err(|_| IoError::new(ErrorKind::InvalidInput, "invalid path"))?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | libc::O_CLOEXEC
            | if i + 1 < parts.len() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: the directory descriptor and NUL-terminated name are valid; no create flag is used.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(IoError::last_os_error());
        }
        // SAFETY: openat returned a new, owned descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(IoError::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if metadata.len() > limit as u64 {
        return Err(IoError::new(ErrorKind::FileTooLarge, "file too large"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(IoError::new(ErrorKind::FileTooLarge, "file too large"));
    }
    Ok(bytes)
}

fn asset_name(src: &str) -> Option<(&str, &str)> {
    let name = src.strip_prefix("assets/")?;
    let (stem, ext) = name.split_once('.')?;
    if stem.len() != 32
        || !stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !matches!(ext, "png" | "jpg")
    {
        return None;
    }
    Some((stem, ext))
}

struct Render<'a> {
    root: &'a Path,
    article_dir: &'a Path,
    done: HashSet<String>,
    unavailable: HashSet<String>,
    assets: BTreeMap<String, Vec<u8>>,
    total: usize,
    strict: bool,
    writer: Writer<Vec<u8>>,
}
impl Render<'_> {
    fn text(&mut self, text: &str) -> Result<()> {
        self.writer
            .write_event(Event::Text(BytesText::new(text)))
            .map_err(io_error)
    }
    fn node(&mut self, node: roxmltree::Node<'_, '_>) -> Result<()> {
        if node.is_text() {
            return self.text(node.text().unwrap_or(""));
        }
        if !node.is_element() {
            return Ok(());
        }
        let name = node.tag_name().name();
        if node
            .attribute("class")
            .is_some_and(|c| c.split_whitespace().any(|s| s == "inoink-switch"))
        {
            return Ok(());
        }
        if name == "a" {
            let href = node.attribute("href").unwrap_or("");
            if href.starts_with("inoink-retry:") {
                return self.text("Image unavailable");
            }
            if !href.starts_with('#') {
                for child in node.children() {
                    self.node(child)?;
                }
                return Ok(());
            }
        }
        if name == "img" {
            let src = node.attribute("src").unwrap_or("");
            let ok = if let Some((stem, ext)) = asset_name(src) {
                if self.assets.contains_key(src) {
                    true
                } else if self.done.contains(stem) && !self.unavailable.contains(src) {
                    let remaining = ASSET_LIMIT.saturating_sub(self.total);
                    match read_file(self.root, &self.article_dir.join(src), remaining) {
                        Ok(bytes)
                            if (ext == "png" && bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
                                || (ext == "jpg" && bytes.starts_with(b"\xff\xd8\xff")) =>
                        {
                            self.total += bytes.len();
                            self.assets.insert(src.to_owned(), bytes);
                            true
                        }
                        Err(e) if self.strict && e.kind() == std::io::ErrorKind::FileTooLarge => {
                            return Err(too_large());
                        }
                        Err(e) if self.strict && e.kind() != std::io::ErrorKind::NotFound => {
                            return Err(io_error(e));
                        }
                        _ => {
                            self.unavailable.insert(src.to_owned());
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if !ok {
                let alt = node.attribute("alt").unwrap_or("").trim();
                if !alt.is_empty() {
                    self.text(alt)?;
                    self.text(" ")?;
                }
                return self.text("Image unavailable");
            }
        }
        let mut start = BytesStart::new(name);
        for attr in node.attributes() {
            let key = attr.name();
            if matches!(
                key,
                "id" | "class"
                    | "title"
                    | "alt"
                    | "src"
                    | "href"
                    | "colspan"
                    | "rowspan"
                    | "scope"
                    | "lang"
                    | "style"
            ) {
                // Do not copy CSS from the cached document: it could reference remote resources.
                if key == "style"
                    || (key == "href" && name != "a")
                    || (key == "src" && name != "img")
                {
                    continue;
                }
                if key == "lang" && attr.namespace() == Some("http://www.w3.org/XML/1998/namespace")
                {
                    start.push_attribute(("xml:lang", attr.value()));
                } else {
                    start.push_attribute((key, attr.value()));
                }
            }
        }
        if name == "html" {
            start.push_attribute(("xmlns", "http://www.w3.org/1999/xhtml"));
        }
        self.writer
            .write_event(Event::Start(start))
            .map_err(io_error)?;
        if name == "head" {
            let mut link = BytesStart::new("link");
            link.push_attribute(("rel", "stylesheet"));
            link.push_attribute(("type", "text/css"));
            link.push_attribute(("href", "article.css"));
            self.writer
                .write_event(Event::Empty(link))
                .map_err(io_error)?;
        }
        for child in node.children() {
            self.node(child)?;
        }
        self.writer
            .write_event(Event::End(BytesEnd::new(name)))
            .map_err(io_error)?;
        if self.writer.get_ref().len() > TEXT_LIMIT {
            return Err(too_large());
        }
        Ok(())
    }
}

/// Export a snapshot while holding a lease. Exports are serialized because leases are not counted.
pub fn export(store: &mut Store, cache: &Cache, id: ArticleId, book_id: &str) -> Result<Vec<u8>> {
    let _permit = EXPORT.lock().map_err(|_| invalid("export unavailable"))?;
    let chapter =
        load_chapter(store, cache, id, true)?.ok_or_else(|| invalid("unknown article"))?;
    debug_assert_eq!(chapter.id, id);
    write_book(&Publication {
        identifier: book_id.to_owned(),
        title: chapter.title.clone(),
        author: chapter.author,
        lang: chapter.lang,
        modified: chapter.modified,
        spine: vec![SpineItem {
            path: "content.xhtml".into(),
            label: chapter.title,
            xhtml: chapter.xhtml,
        }],
        assets: chapter.assets,
    })
}

/// Copy a leased chapter. The caller must hold EXPORT for the entire book.
pub(crate) fn load_chapter(
    store: &mut Store,
    cache: &Cache,
    id: ArticleId,
    allow_feed_fallback: bool,
) -> Result<Option<Chapter>> {
    cache.with_content_files(|| load_chapter_locked(store, cache, id, allow_feed_fallback))
}

fn load_chapter_locked(
    store: &mut Store,
    cache: &Cache,
    id: ArticleId,
    allow_feed_fallback: bool,
) -> Result<Option<Chapter>> {
    let Some(rec) = store.article_record(id)? else {
        return Ok(None);
    };
    let version = store.latest_version(id)?;
    if let Some(v) = &version {
        store.lease(id, v.version)?;
    }
    let result = (|| {
        let mut fallback = false;
        let html = if let Some(v) = &version {
            let path = cache.version_path(id, v.version);
            let relative = path
                .strip_prefix(cache.root())
                .map_err(|_| invalid("bad cache path"))?;
            match read_file(cache.root(), relative, TEXT_LIMIT) {
                Ok(bytes) => {
                    if v.bytes < 0 || bytes.len() as i64 != v.bytes || sha256_hex(&bytes) != v.hash
                    {
                        return Err(invalid("corrupt cached article"));
                    }
                    String::from_utf8(bytes).map_err(|_| invalid("invalid cached article"))?
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fallback = true;
                    String::new()
                }
                Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => return Err(too_large()),
                Err(e) => return Err(io_error(e)),
            }
        } else {
            fallback = true;
            String::new()
        };
        if fallback && !allow_feed_fallback {
            return Ok(None);
        }
        let html = if fallback {
            if rec.summary_html.len() > TEXT_LIMIT {
                return Err(too_large());
            }
            let base = (!rec.canonical_url.is_empty()).then_some(rec.canonical_url.as_str());
            prepare_article_bounded(
                &rec.summary_html,
                base,
                &rec.article_meta(None),
                &AssetMap::new(),
                inoink::content::PreparationLimits {
                    external_links: false,
                    ..crate::worker::PREPARATION_LIMITS
                },
            )
            .ok_or_else(too_large)?
            .html
        } else {
            html
        };
        if html.len() > TEXT_LIMIT {
            return Err(too_large());
        }
        let doc = roxmltree::Document::parse_with_options(
            &html,
            roxmltree::ParsingOptions {
                allow_dtd: false,
                ..Default::default()
            },
        )
        .map_err(io_error)?;
        let lang = doc
            .root_element()
            .attribute(("http://www.w3.org/XML/1998/namespace", "lang"))
            .unwrap_or("und");
        let done = store
            .assets(id)?
            .into_iter()
            .filter(|a| a.state == "done")
            .map(|a| a.name)
            .collect();
        let article_dir = cache.article_dir(id);
        let relative_dir = article_dir
            .strip_prefix(cache.root())
            .map_err(|_| invalid("bad cache path"))?;
        let mut render = Render {
            root: cache.root(),
            article_dir: relative_dir,
            done,
            unavailable: HashSet::new(),
            assets: BTreeMap::new(),
            total: 0,
            strict: !allow_feed_fallback,
            writer: Writer::new(Vec::new()),
        };
        render.node(doc.root_element())?;
        let mut content = render.writer.into_inner();
        if fallback {
            let marker = b"<p>Feed version</p>";
            if let Some(pos) = content.windows(6).position(|w| w == b"<body>") {
                content.splice(pos + 6..pos + 6, marker.iter().copied());
            }
        }
        if content.len() > TEXT_LIMIT {
            return Err(too_large());
        }
        let title = if rec.title.trim().is_empty() {
            "Untitled article"
        } else {
            &rec.title
        };
        let author = if rec.author.trim().is_empty() {
            &rec.origin_title
        } else {
            &rec.author
        };
        Ok(Some(Chapter {
            id,
            title: title.to_owned(),
            author: author.to_owned(),
            lang: lang.to_owned(),
            modified: rec.published,
            xhtml: content,
            assets: render.assets,
        }))
    })();
    let release = match version {
        Some(v) => store.release_lease(id, v.version),
        None => Ok(()),
    };
    match (result, release) {
        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
        (Ok(chapter), Ok(())) => Ok(chapter),
    }
}

pub(crate) fn escape(s: &str) -> String {
    let xml: String = s
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '\u{fffe}' | '\u{ffff}'))
        .collect();
    quick_xml::escape::escape(xml).into_owned()
}

/// Package already-rendered chapters; callers hold EXPORT while loading a book.
pub(crate) fn write_book(book: &Publication) -> Result<Vec<u8>> {
    if book.spine.is_empty() {
        return Err(invalid("empty publication"));
    }
    let mut names = HashSet::new();
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut links = String::new();
    let mut text_bytes = 0usize;
    for (i, item) in book.spine.iter().enumerate() {
        // XHTML is always directly under OEBPS; reserve packaging filenames.
        if item.path.is_empty()
            || !item.path.ends_with(".xhtml")
            || !item
                .path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || item.path == "nav.xhtml"
            || !names.insert(item.path.as_str())
        {
            return Err(invalid("unsafe spine path"));
        }
        text_bytes = text_bytes
            .checked_add(item.xhtml.len())
            .ok_or_else(too_large)?;
        manifest.push_str(&format!(
            "<item id=\"s{i}\" href=\"{}\" media-type=\"application/xhtml+xml\"/>",
            escape(&item.path)
        ));
        spine.push_str(&format!("<itemref idref=\"s{i}\"/>"));
        links.push_str(&format!(
            "<li><a href=\"{}\">{}</a></li>",
            escape(&item.path),
            escape(&item.label)
        ));
    }
    let mut asset_bytes = 0usize;
    for (i, (name, bytes)) in book.assets.iter().enumerate() {
        // Legacy assets use 32 hex digits, editions use SHA-256 (64).
        let Some(rest) = name.strip_prefix("assets/") else {
            return Err(invalid("unsafe asset path"));
        };
        let Some((stem, ext)) = rest.split_once('.') else {
            return Err(invalid("unsafe asset path"));
        };
        if !matches!(stem.len(), 32 | 64)
            || !stem
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !matches!(ext, "png" | "jpg")
        {
            return Err(invalid("unsafe asset path"));
        }
        asset_bytes = asset_bytes.checked_add(bytes.len()).ok_or_else(too_large)?;
        let mime = if ext == "png" {
            "image/png"
        } else {
            "image/jpeg"
        };
        manifest.push_str(&format!(
            "<item id=\"a{i}\" href=\"{}\" media-type=\"{mime}\"/>",
            escape(name)
        ));
    }
    if asset_bytes > ASSET_LIMIT {
        return Err(too_large());
    }
    let modified = time::OffsetDateTime::from_unix_timestamp(book.modified)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(io_error)?;
    let opf = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"uid\"><metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:identifier id=\"uid\">urn:inoink:{}</dc:identifier><dc:title>{}</dc:title><dc:language>{}</dc:language><dc:creator>{}</dc:creator><meta property=\"dcterms:modified\">{modified}</meta></metadata><manifest><item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\" properties=\"nav\"/><item id=\"css\" href=\"article.css\" media-type=\"text/css\"/>{manifest}</manifest><spine>{spine}</spine></package>", escape(&book.identifier), escape(&book.title), escape(&book.lang), escape(&book.author));
    let nav = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"{}\"><head><title>Contents</title></head><body><nav epub:type=\"toc\" id=\"toc\"><h1>Contents</h1><ol>{links}</ol></nav></body></html>", escape(&book.lang));
    if text_bytes.checked_add(nav.len()).ok_or_else(too_large)? > TEXT_LIMIT {
        return Err(too_large());
    }
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default()
        .last_modified_time(zip::DateTime::default())
        .compression_method(zip::CompressionMethod::Stored);
    let deflated = stored.compression_method(zip::CompressionMethod::Deflated);
    fn add(
        zip: &mut zip::ZipWriter<Cursor<Vec<u8>>>,
        name: &str,
        bytes: &[u8],
        opts: SimpleFileOptions,
    ) -> Result<()> {
        zip.start_file(name, opts).map_err(io_error)?;
        zip.write_all(bytes).map_err(io_error)
    }
    add(&mut zip, "mimetype", b"application/epub+zip", stored)?;
    add(&mut zip, "META-INF/container.xml", b"<?xml version=\"1.0\"?><container xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\" version=\"1.0\"><rootfiles><rootfile full-path=\"OEBPS/package.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container>", deflated)?;
    add(&mut zip, "OEBPS/package.opf", opf.as_bytes(), deflated)?;
    add(&mut zip, "OEBPS/nav.xhtml", nav.as_bytes(), deflated)?;
    for item in &book.spine {
        add(
            &mut zip,
            &format!("OEBPS/{}", item.path),
            &item.xhtml,
            deflated,
        )?;
    }
    add(&mut zip, "OEBPS/article.css", b"img { max-width: 100%; height: auto; } pre, code { white-space: pre-wrap; overflow-wrap: anywhere; }", deflated)?;
    for (name, bytes) in &book.assets {
        add(&mut zip, &format!("OEBPS/{name}"), bytes, deflated)?;
    }
    let bytes = zip.finish().map_err(io_error)?.into_inner();
    if bytes.len() > ZIP_LIMIT {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use inoink::cache::CacheConfig;
    use inoink::model::DownloadState;
    use inoink::store::ArticleRecord;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, Store, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_in_memory("account").unwrap();
        store
            .upsert_article(
                &ArticleRecord {
                    id: 42,
                    title: "A & B".into(),
                    origin_title: "Source".into(),
                    summary_html: "<p>Hello <a href=\"https://example.com\">world</a></p>".into(),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let cache = Cache::new(dir.path(), "account", CacheConfig::default());
        (dir, store, cache)
    }
    fn entry(zip: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> String {
        let mut value = String::new();
        zip.by_name(name)
            .unwrap()
            .read_to_string(&mut value)
            .unwrap();
        value
    }
    fn publish(store: &mut Store, cache: &Cache, html: &str) {
        let id = ArticleId(42);
        fs::create_dir_all(cache.article_dir(id)).unwrap();
        fs::write(cache.version_path(id, 1), html).unwrap();
        store
            .publish_version(
                id,
                "raw",
                &sha256_hex(html.as_bytes()),
                "",
                html.len() as i64,
                "title",
                "body",
                DownloadState::Complete,
            )
            .unwrap();
    }
    #[test]
    fn fallback_is_stable_and_valid() {
        let (_dir, mut store, cache) = fixture();
        let first = export(&mut store, &cache, ArticleId(42), "abcd").unwrap();
        assert_eq!(
            first,
            export(&mut store, &cache, ArticleId(42), "abcd").unwrap()
        );
        let mut zip = zip::ZipArchive::new(Cursor::new(first)).unwrap();
        let mime = zip.by_index(0).unwrap();
        assert_eq!(mime.name(), "mimetype");
        assert_eq!(mime.compression(), zip::CompressionMethod::Stored);
        drop(mime);
        for name in [
            "META-INF/container.xml",
            "OEBPS/package.opf",
            "OEBPS/nav.xhtml",
            "OEBPS/content.xhtml",
        ] {
            let xml = entry(&mut zip, name);
            roxmltree::Document::parse(&xml).unwrap();
        }
        let text = entry(&mut zip, "OEBPS/content.xhtml");
        assert!(text.contains("Feed version"));
        assert!(text.contains("A &amp; B"));
        assert!(!text.contains("https://"));
    }
    #[test]
    fn fallback_does_not_resolve_repeated_relative_links() {
        let (_dir, mut store, cache) = fixture();
        store
            .upsert_article(
                &ArticleRecord {
                    id: 42,
                    canonical_url: format!("https://example.com/{}/", "a".repeat(4000)),
                    summary_html: format!(
                        "{}<a href='#part'>anchor</a><p id='part'>end</p>",
                        "<a href='x'>text</a>".repeat(5000)
                    ),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let chapter = load_chapter(&mut store, &cache, ArticleId(42), true)
            .unwrap()
            .unwrap();
        let text = String::from_utf8(chapter.xhtml).unwrap();
        assert!(text.contains("text"));
        assert!(text.contains("href=\"#part\""));
        assert!(!text.contains("https://example.com"));
    }
    #[test]
    fn assets_links_and_release_on_corruption() {
        let (_dir, mut store, cache) = fixture();
        let name = "0123456789abcdef0123456789abcdef";
        let html = format!("<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>T</title></head><body><a href=\"#part\">go</a><p id=\"part\" title=\"A &amp; B &quot;C&quot;\">ok</p><p><a href=\"inoink-retry:x\">[Image unavailable — retry]</a> image alt</p><img src=\"assets/{name}.png\" alt=\"math\"/><img src=\"../evil.png\" alt=\"bad\"/><p class=\"inoink-switch\">remove</p></body></html>");
        publish(&mut store, &cache, &html);
        store
            .set_asset(ArticleId(42), name, "math", "done", 8)
            .unwrap();
        fs::create_dir_all(cache.article_dir(ArticleId(42)).join("assets")).unwrap();
        fs::write(
            cache
                .article_dir(ArticleId(42))
                .join(format!("assets/{name}.png")),
            b"\x89PNG\r\n\x1a\n",
        )
        .unwrap();
        let bytes = export(&mut store, &cache, ArticleId(42), "abcd").unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert!(zip.by_name(&format!("OEBPS/assets/{name}.png")).is_ok());
        let text = entry(&mut zip, "OEBPS/content.xhtml");
        assert!(text.contains("#part"));
        assert_eq!(text.matches("Image unavailable").count(), 2);
        assert!(text.contains("image alt"));
        let parsed = roxmltree::Document::parse(&text).unwrap();
        assert_eq!(
            parsed
                .descendants()
                .find(|n| n.attribute("id") == Some("part"))
                .unwrap()
                .attribute("title"),
            Some("A & B \"C\"")
        );
        assert!(!text.contains("inoink-retry"));
        assert!(!text.contains("remove"));
        fs::write(cache.version_path(ArticleId(42), 1), "corrupt").unwrap();
        assert!(export(&mut store, &cache, ArticleId(42), "abcd").is_err());
        assert!(!store.is_leased(ArticleId(42)).unwrap());
    }
    #[test]
    fn strict_load_skips_missing_and_releases_lease() {
        let (_dir, mut store, cache) = fixture();
        assert!(load_chapter(&mut store, &cache, ArticleId(42), false)
            .unwrap()
            .is_none());
        publish(&mut store, &cache, "<html><head/><body>ok</body></html>");
        let chapter = load_chapter(&mut store, &cache, ArticleId(42), false)
            .unwrap()
            .unwrap();
        assert_eq!(chapter.id, ArticleId(42));
        assert!(!store.is_leased(ArticleId(42)).unwrap());
        fs::remove_file(cache.version_path(ArticleId(42), 1)).unwrap();
        assert!(load_chapter(&mut store, &cache, ArticleId(42), false)
            .unwrap()
            .is_none());
        assert!(!store.is_leased(ArticleId(42)).unwrap());
    }
    #[test]
    fn multiple_chapters_and_unsafe_paths() {
        let mut book = Publication {
            identifier: "id&1".into(),
            title: "A & B".into(),
            author: "Author <name>".into(),
            lang: "en".into(),
            modified: 0,
            spine: vec![
                SpineItem {
                    path: "index.xhtml".into(),
                    label: "Index & contents".into(),
                    xhtml: b"<html/>".to_vec(),
                },
                SpineItem {
                    path: "a-0123456789abcdef.xhtml".into(),
                    label: "Article <one>".into(),
                    xhtml: b"<html/>".to_vec(),
                },
            ],
            assets: BTreeMap::from([(format!("assets/{}.png", "a".repeat(64)), vec![1, 2, 3])]),
        };
        let bytes = write_book(&book).unwrap();
        assert_eq!(bytes, write_book(&book).unwrap());
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        for i in 0..zip.len() {
            assert!(zip.by_index(i).unwrap().last_modified() == Some(zip::DateTime::default()));
        }
        let opf = entry(&mut zip, "OEBPS/package.opf");
        let nav = entry(&mut zip, "OEBPS/nav.xhtml");
        roxmltree::Document::parse(&opf).unwrap();
        roxmltree::Document::parse(&nav).unwrap();
        assert!(opf.contains("A &amp; B"));
        assert!(nav.contains("Article &lt;one&gt;"));
        assert!(zip
            .by_name(&format!("OEBPS/assets/{}.png", "a".repeat(64)))
            .is_ok());
        book.spine[0].path = "../escape.xhtml".into();
        assert!(write_book(&book).is_err());
    }
    #[test]
    fn rejects_symlinks_and_bad_names() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real"), b"data").unwrap();
        symlink("real", dir.path().join("link")).unwrap();
        assert!(read_file(dir.path(), Path::new("link"), 100).is_err());
        assert!(read_file(dir.path(), Path::new("../real"), 100).is_err());
        assert!(read_file(dir.path(), Path::new("real"), 3).is_err());
        fs::create_dir(dir.path().join("subdir")).unwrap();
        symlink("subdir", dir.path().join("root-link")).unwrap();
        assert!(read_file(&dir.path().join("root-link"), Path::new("anything"), 100).is_err());
        assert!(read_file(dir.path(), Path::new("root-link/anything"), 100).is_err());
        assert!(asset_name("assets/../../secret.png").is_none());
    }
}
