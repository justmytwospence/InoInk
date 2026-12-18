//! Assemble an offline, linked edition from already prepared chapters.
use std::collections::{BTreeMap, HashMap, HashSet};

use inoink::content::format_read_time;
use inoink::error::{Error, Result};
use inoink::model::{ArticleId, ArticleSummary};
use inoink::util::sha256_hex;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};

use crate::epub::{escape, write_book, Chapter, Publication, SpineItem};

pub struct Section {
    pub label: String,
    pub rows: Vec<ArticleSummary>,
}

fn invalid(message: &str) -> Error {
    Error::InvalidRequest(message.into())
}

fn path(id: ArticleId) -> String {
    format!("a-{:016x}.xhtml", id.0)
}

// Only the cache's flat, validated image names may be referenced by a chapter.
fn asset_path(name: &str, bytes: &[u8]) -> Result<String> {
    let name = name
        .strip_prefix("assets/")
        .ok_or_else(|| invalid("invalid image path"))?;
    let (stem, ext) = name
        .split_once('.')
        .ok_or_else(|| invalid("invalid image path"))?;
    if stem.len() != 32
        || !stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid("invalid image path"));
    }
    if !((ext == "png" && bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
        || (ext == "jpg" && bytes.starts_with(b"\xff\xd8\xff")))
    {
        return Err(invalid("invalid image data"));
    }
    Ok(format!("assets/{}.{}", sha256_hex(bytes), ext))
}

fn chapter_xhtml(
    chapter: &Chapter,
    section: &str,
    assets: &mut BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>> {
    let mut names = HashMap::new();
    for (name, bytes) in &chapter.assets {
        let target = asset_path(name, bytes)?;
        assets
            .entry(target.clone())
            .or_insert_with(|| bytes.clone());
        names.insert(name.as_str(), target);
    }
    // Parse first, disallowing DTDs and malformed documents before copying any markup.
    let xml = std::str::from_utf8(&chapter.xhtml).map_err(|_| invalid("invalid chapter XHTML"))?;
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            ..Default::default()
        },
    )
    .map_err(|_| invalid("invalid chapter XHTML"))?;
    if doc
        .root_element()
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "body")
        .count()
        != 1
    {
        return Err(invalid("invalid chapter body"));
    }
    let contents = format!("<p><a href=\"index.xhtml#{section}\">Contents</a></p>");
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Vec::new());
    loop {
        let event = reader
            .read_event()
            .map_err(|_| invalid("invalid chapter XHTML"))?;
        match event {
            Event::Eof => break,
            Event::Start(ref e) if e.local_name().as_ref() == b"body" => {
                writer
                    .write_event(event)
                    .map_err(|e| Error::Io(e.to_string()))?;
                writer.get_mut().extend_from_slice(contents.as_bytes());
            }
            Event::End(ref e) if e.local_name().as_ref() == b"body" => {
                writer.get_mut().extend_from_slice(contents.as_bytes());
                writer
                    .write_event(event)
                    .map_err(|e| Error::Io(e.to_string()))?;
            }
            Event::Start(ref e) | Event::Empty(ref e) if e.local_name().as_ref() == b"img" => {
                let tag = std::str::from_utf8(e.name().as_ref())
                    .map_err(|_| invalid("invalid image tag"))?
                    .to_owned();
                let mut replacement = BytesStart::new(tag);
                let mut found = false;
                for attr in e.attributes() {
                    let attr = attr.map_err(|_| invalid("invalid image attribute"))?;
                    let key = std::str::from_utf8(attr.key.as_ref())
                        .map_err(|_| invalid("invalid image attribute"))?;
                    let value = attr
                        .unescape_value()
                        .map_err(|_| invalid("invalid image attribute"))?;
                    if key == "src" {
                        let target = names
                            .get(value.as_ref())
                            .ok_or_else(|| invalid("missing image"))?;
                        replacement.push_attribute((key, target.as_str()));
                        found = true;
                    } else {
                        replacement.push_attribute((key, value.as_ref()));
                    }
                }
                if !found {
                    return Err(invalid("missing image source"));
                }
                let replacement = if matches!(event, Event::Empty(_)) {
                    Event::Empty(replacement)
                } else {
                    Event::Start(replacement)
                };
                writer
                    .write_event(replacement)
                    .map_err(|e| Error::Io(e.to_string()))?;
            }
            _ => writer
                .write_event(event)
                .map_err(|e| Error::Io(e.to_string()))?,
        }
    }
    Ok(writer.into_inner())
}

/// Build the index in section order and include each referenced chapter once.
pub fn assemble(sections: &[Section], chapters: &[Chapter], identifier: &str) -> Result<Vec<u8>> {
    let mut by_id = HashMap::new();
    for chapter in chapters {
        if by_id.insert(chapter.id, chapter).is_some() {
            return Err(invalid("duplicate chapter"));
        }
    }
    let saved: HashSet<_> = sections
        .iter()
        .filter(|s| s.label == "Read later")
        .flat_map(|s| s.rows.iter().map(|r| r.id))
        .collect();
    let mut index = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\"><head><title>InoInk</title><link rel=\"stylesheet\" type=\"text/css\" href=\"article.css\"/></head><body><h1>InoInk</h1>");
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut first_section = None;
    for (number, section) in sections.iter().enumerate() {
        let rows: Vec<_> = section
            .rows
            .iter()
            .filter(|row| by_id.contains_key(&row.id))
            .collect();
        if rows.is_empty() {
            continue;
        }
        let anchor = format!("section-{number}");
        first_section.get_or_insert_with(|| anchor.clone());
        index.push_str(&format!(
            "<h2 id=\"{anchor}\">{}</h2>",
            escape(&section.label)
        ));
        for row in rows {
            if seen.insert(row.id) {
                ordered.push(by_id[&row.id]);
            }
            let title = if row.title.trim().is_empty() {
                "Untitled article"
            } else {
                &row.title
            };
            let time =
                format_read_time(row.words).unwrap_or_else(|| "Reading time unknown".to_owned());
            let marker = if row.starred || saved.contains(&row.id) {
                " · Saved"
            } else {
                ""
            };
            index.push_str(&format!(
                "<p><a href=\"{}\">{}</a><br/><small>{} · {}{marker}</small></p>",
                path(row.id),
                escape(title),
                escape(&row.source),
                time
            ));
        }
    }
    let first_section = first_section.ok_or_else(|| invalid("no prepared articles"))?;
    index.push_str("</body></html>");
    let mut spine = vec![SpineItem {
        path: "index.xhtml".into(),
        label: "InoInk".into(),
        xhtml: index.into_bytes(),
    }];
    let mut assets = BTreeMap::new();
    let mut modified = 0;
    for chapter in ordered {
        modified = modified.max(chapter.modified);
        spine.push(SpineItem {
            path: path(chapter.id),
            label: chapter.title.clone(),
            xhtml: chapter_xhtml(chapter, &first_section, &mut assets)?,
        });
    }
    write_book(&Publication {
        identifier: identifier.into(),
        title: "InoInk".into(),
        author: "Inoreader".into(),
        lang: "mul".into(),
        modified,
        spine,
        assets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use inoink::content::math::{render, MathMode};
    use inoink::model::DownloadState;
    use std::io::{Cursor, Read};
    use zip::ZipArchive;

    fn row(id: u64, title: &str) -> ArticleSummary {
        ArticleSummary {
            id: ArticleId(id),
            title: title.into(),
            source: "Example & Source".into(),
            published: 1_700_000_000,
            timestamp_usec: 0,
            read: false,
            starred: false,
            archived: false,
            download: DownloadState::Complete,
            words: 450,
            new: false,
            progress: 0,
            finished: false,
            kind: None,
            length_secs: 0,
            saved_at: 0,
        }
    }

    fn fixture() -> (Vec<Section>, Vec<Chapter>) {
        let mut picture = RgbImage::from_pixel(320, 120, Rgb([255, 255, 255]));
        // High-contrast bands and shapes remain recognizable on an e-ink screen.
        for (x, y, pixel) in picture.enumerate_pixels_mut() {
            if (x > 18 && x < 302 && (y == 18 || y == 101))
                || (y > 18 && y < 101 && (x == 18 || x == 301))
                || (x > 45 && x < 110 && y > 35 && y < 85)
                || (x > 150 && x < 270 && y > 48 && y < 70)
            {
                *pixel = Rgb([0, 0, 0]);
            }
        }
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(picture.clone())
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let mut jpeg = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(picture)
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .unwrap();
        let formula = render(r"E = mc^2", MathMode::Display).unwrap().png;
        let image_name = format!("assets/{}.png", "1".repeat(32));
        let jpeg_name = format!("assets/{}.jpg", "2".repeat(32));
        let math_name = format!("assets/{}.png", "3".repeat(32));
        let mut rows = Vec::new();
        let mut chapters = Vec::new();
        for n in 1..=18 {
            let title = match n {
                1 | 2 => "A repeated headline".to_owned(),
                12 => "A deliberately long headline that wraps across several lines on the small e-ink display and still opens the correct article".to_owned(),
                _ => format!("Synthetic headline {n:02}: a story for offline reading"),
            };
            rows.push(row(n, &title));
            let mut assets = BTreeMap::new();
            let body = if n == 1 {
                assets.insert(image_name.clone(), png.get_ref().clone());
                assets.insert(jpeg_name.clone(), jpeg.get_ref().clone());
                assets.insert(math_name.clone(), formula.clone());
                format!("<h1>{}</h1><p>A long article for page turns.</p><figure><img src=\"{}\" alt=\"High contrast illustration\"/><figcaption>Figure 1: a high contrast test image.</figcaption></figure><p><img src=\"{}\" alt=\"JPEG test image\"/></p><p>Rendered formula: <img src=\"{}\" alt=\"E equals m c squared\"/></p><pre><code>let answer = 42;</code></pre><table><tr><th>Item</th><th>Value</th></tr><tr><td>Answer</td><td>42</td></tr></table>{}", escape(&title), image_name, jpeg_name, math_name, "<p>Offline reading should remain comfortable across several pages. This paragraph is synthetic and contains no private data.</p>".repeat(35))
            } else if n == 2 {
                // Same bytes under another source name must become one publication asset.
                let other = format!("assets/{}.png", "4".repeat(32));
                assets.insert(other.clone(), png.get_ref().clone());
                format!("<h1>{}</h1><p>A short article.</p><img src=\"{}\" alt=\"Repeated illustration\"/>", escape(&title), other)
            } else {
                format!(
                    "<h1>{}</h1><p>This is synthetic article {n}.</p>",
                    escape(&title)
                )
            };
            chapters.push(Chapter { id: ArticleId(n), title, author: "Synthetic author".into(), lang: "en".into(), modified: 1_700_000_000 + n as i64, xhtml: format!("<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\"><head><title>Test</title><link rel=\"stylesheet\" href=\"article.css\"/></head><body>{body}</body></html>").into_bytes(), assets });
        }
        let sections = vec![
            Section {
                label: "Unread".into(),
                rows: rows[..12].to_vec(),
            },
            Section {
                label: "Read later".into(),
                rows: vec![
                    rows[0].clone(),
                    rows[12].clone(),
                    rows[13].clone(),
                    rows[14].clone(),
                ],
            },
            Section {
                label: "Archive".into(),
                rows: rows[15..].to_vec(),
            },
        ];
        (sections, chapters)
    }

    fn book() -> Vec<u8> {
        let (sections, chapters) = fixture();
        assemble(&sections, &chapters, "synthetic-eego-fixture").unwrap()
    }

    fn contents(zip: &mut ZipArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn linked_deterministic_publication() {
        let bytes = book();
        assert_eq!(bytes, book());
        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(zip.by_index(0).unwrap().name(), "mimetype");
        let opf = String::from_utf8(contents(&mut zip, "OEBPS/package.opf")).unwrap();
        let doc = roxmltree::Document::parse(&opf).unwrap();
        let refs: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name(("http://www.idpf.org/2007/opf", "itemref")))
            .collect();
        assert_eq!(refs.len(), 19);
        let first = refs[0].attribute("idref").unwrap();
        assert!(doc.descendants().any(
            |n| n.attribute("id") == Some(first) && n.attribute("href") == Some("index.xhtml")
        ));
        let index = String::from_utf8(contents(&mut zip, "OEBPS/index.xhtml")).unwrap();
        let index_doc = roxmltree::Document::parse(&index).unwrap();
        let links: Vec<_> = index_doc
            .descendants()
            .filter(|n| n.has_tag_name(("http://www.w3.org/1999/xhtml", "a")))
            .map(|n| n.attribute("href").unwrap().to_owned())
            .collect();
        assert_eq!(links.len(), 19);
        assert_eq!(links.iter().collect::<HashSet<_>>().len(), 18);
        assert!(index.contains("Saved"));
        let nav = String::from_utf8(contents(&mut zip, "OEBPS/nav.xhtml")).unwrap();
        let nav_doc = roxmltree::Document::parse(&nav).unwrap();
        let nav_links: Vec<_> = nav_doc
            .descendants()
            .filter(|n| n.has_tag_name(("http://www.w3.org/1999/xhtml", "a")))
            .collect();
        assert_eq!(nav_links.len(), 19);
        assert_eq!(nav_links[0].attribute("href"), Some("index.xhtml"));
        let mut images = HashSet::new();
        for link in &links {
            let chapter = String::from_utf8(contents(&mut zip, &format!("OEBPS/{link}"))).unwrap();
            let doc = roxmltree::Document::parse(&chapter).unwrap();
            let returns: Vec<_> = doc
                .descendants()
                .filter(|n| n.has_tag_name(("http://www.w3.org/1999/xhtml", "a")))
                .collect();
            assert_eq!(returns.len(), 2);
            for a in returns {
                let anchor = a
                    .attribute("href")
                    .unwrap()
                    .strip_prefix("index.xhtml#")
                    .unwrap();
                assert!(index_doc
                    .descendants()
                    .any(|n| n.attribute("id") == Some(anchor)));
            }
            for img in doc
                .descendants()
                .filter(|n| n.has_tag_name(("http://www.w3.org/1999/xhtml", "img")))
            {
                let src = img.attribute("src").unwrap();
                assert!(src.starts_with("assets/"));
                let data = contents(&mut zip, &format!("OEBPS/{src}"));
                image::load_from_memory(&data).unwrap();
                images.insert(src.to_owned());
            }
        }
        assert_eq!(images.len(), 3);
    }

    #[test]
    fn rejects_empty_publication() {
        let (sections, _) = fixture();
        assert!(assemble(&sections, &[], "test").is_err());
    }

    #[test]
    fn rejects_unsafe_or_missing_images() {
        let (sections, mut chapters) = fixture();
        chapters[0].assets.clear();
        assert!(assemble(&sections, &chapters, "test").is_err());
        let (sections, mut chapters) = fixture();
        chapters[0]
            .assets
            .insert("assets/../bad.png".into(), vec![1]);
        assert!(assemble(&sections, &chapters, "test").is_err());
    }

    #[test]
    #[ignore]
    fn write_eego_fixture() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/crosspoint-fixture");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("InoInk.epub"), book()).unwrap();
    }
}
