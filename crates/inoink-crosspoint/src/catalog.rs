//! Read-only CrossPoint catalog backed by the shared article query engine.

use crate::pairing::Device;
use inoink::content::format_read_time;
use inoink::model::{ArticleId, ArticleQuery, ArticleSort, Collection, StreamId, ViewOptions};
use inoink::store::Store;
use inoink::util::sha256_hex;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct List {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub author: String,
}

/// Exactly one of `list` and `q` must be supplied.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogQuery {
    pub list: Option<String>,
    pub q: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug)]
pub enum CatalogError {
    Invalid,
    NotFound,
    Store,
}

impl From<inoink::error::Error> for CatalogError {
    fn from(_: inoink::error::Error) -> Self {
        Self::Store
    }
}

pub type Result<T> = std::result::Result<T, CatalogError>;

fn shortcut_id(prefix: &str, value: &str) -> String {
    format!("{prefix}-{}", &sha256_hex(value.as_bytes())[..32])
}

fn index(store: &Store) -> Result<Vec<(List, Collection)>> {
    let mut entries = vec![
        (
            List {
                id: "unread".into(),
                title: "Unread".into(),
            },
            Collection::Unread,
        ),
        (
            List {
                id: "later".into(),
                title: "Read later".into(),
            },
            Collection::Starred,
        ),
        (
            List {
                id: "archive".into(),
                title: "Archive".into(),
            },
            Collection::Archived,
        ),
    ];
    let mut candidates = Vec::new();
    for folder in store.folders_in_order()? {
        candidates.push((
            List {
                id: shortcut_id("f", &folder),
                title: clean(&format!("Folder: {folder}"), 160),
            },
            Collection::Folder(folder),
        ));
    }
    for sub in store.subscriptions()? {
        candidates.push((
            List {
                id: shortcut_id("s", &sub.id),
                title: clean(&format!("Feed: {}", sub.title), 160),
            },
            Collection::Feed(StreamId::new(&sub.id)),
        ));
    }
    for candidate in candidates {
        if entries.len() == 64 {
            break;
        }
        entries.push(candidate);
        let lists: Vec<&List> = entries.iter().map(|(list, _)| list).collect();
        // Include the exact response envelope and JSON escaping in the bound.
        if serde_json::to_vec(&serde_json::json!({ "lists": lists }))
            .map_err(inoink::error::Error::from)?
            .len()
            > 16 * 1024
        {
            entries.pop();
        }
    }
    Ok(entries)
}

pub fn lists(store: &Store) -> Result<Vec<List>> {
    Ok(index(store)?.into_iter().map(|(list, _)| list).collect())
}

/// Encode an article ID without exposing it to JavaScript as a number.
pub fn book_id(device: &Device, article: ArticleId) -> String {
    format!("{}-{:016x}", device.id, article.0)
}

/// Parse canonical IDs belonging to this pairing, retaining all 64 article ID bits.
pub fn parse_book_id(device: &Device, value: &str) -> Option<ArticleId> {
    let (pairing, article) = value.split_once('-')?;
    if pairing != device.id || !lower_hex(pairing, 16) || !lower_hex(article, 16) {
        return None;
    }
    Some(ArticleId(u64::from_str_radix(article, 16).ok()?))
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn clean(value: &str, max: usize) -> String {
    let mut result = String::new();
    let mut space = false;
    for ch in value.chars() {
        if ch.is_whitespace() || ch.is_control() {
            space = !result.is_empty();
        } else {
            let extra = ch.len_utf8() + usize::from(space);
            if result.len() + extra > max {
                break;
            }
            if space {
                result.push(' ');
            }
            result.push(ch);
            space = false;
        }
    }
    result
}

pub fn catalog(store: &Store, device: &Device, query: CatalogQuery) -> Result<Vec<Item>> {
    if query.offset > 1_000_000 || !(1..=17).contains(&query.limit) || !lower_hex(&device.id, 16) {
        return Err(CatalogError::Invalid);
    }
    let (collection, search) = match (query.list, query.q) {
        (Some(id), None) => {
            let collection = index(store)?
                .into_iter()
                .find(|(list, _)| list.id == id)
                .map(|(_, collection)| collection)
                .ok_or(CatalogError::NotFound)?;
            (Some(collection), None)
        }
        (None, Some(text)) => {
            let text = text.trim();
            if text.is_empty() || text.len() > 256 {
                return Err(CatalogError::Invalid);
            }
            (None, Some(text.to_string()))
        }
        _ => return Err(CatalogError::Invalid),
    };
    let options = collection
        .as_ref()
        .map(|c| ViewOptions::default_for(c).effective(c));
    let mut q = ArticleQuery {
        collection,
        search,
        limit: query.limit,
        ..Default::default()
    };
    if let Some(options) = options {
        q.unread_only = options.unread_only;
        q.group = options.group;
        q.sort = options.sort;
        q.progress = options.progress;
        q.kind = options.kind;
    } else {
        q.sort = ArticleSort::Newest;
    }
    Ok(store
        .query_articles_at_offset(&q, query.offset)?
        .items
        .into_iter()
        .map(|article| {
            let title = clean(&article.title, 160);
            let source = clean(&article.source, 96);
            let subtitle = match format_read_time(article.words) {
                Some(time) if !source.is_empty() => format!("{source} · {time}"),
                Some(time) => time,
                None => source,
            };
            Item {
                id: book_id(device, article.id),
                title: if title.is_empty() {
                    "Untitled article".into()
                } else {
                    title
                },
                author: clean(&subtitle, 96),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use inoink::store::Subscription;

    #[test]
    fn ids_and_text_are_canonical_and_bounded() {
        let device = Device {
            id: "0123456789abcdef".into(),
        };
        let id = book_id(&device, ArticleId(u64::MAX));
        assert_eq!(parse_book_id(&device, &id), Some(ArticleId(u64::MAX)));
        assert!(parse_book_id(&device, "0123456789abcdef-FFFFFFFFFFFFFFFF").is_none());
        assert!(parse_book_id(&device, "1111111111111111-ffffffffffffffff").is_none());
        assert_eq!(clean(" \nhello\u{0}  world  ", 160), "hello world");
        assert_eq!(clean(&"é".repeat(100), 159).len(), 158);
    }

    #[test]
    fn oversized_escaped_labels_do_not_hide_later_shortcuts() {
        let mut store = Store::open_in_memory("account").unwrap();
        let subs: Vec<_> = ["\"\\é".repeat(10000), "Normal".into()]
            .into_iter()
            .enumerate()
            .map(|(i, title)| Subscription {
                id: format!("feed/{i}"),
                title,
                url: String::new(),
                html_url: String::new(),
                sort_id: String::new(),
                first_item_usec: 0,
                folders: vec![],
            })
            .collect();
        store.replace_subscriptions(&subs).unwrap();
        let entries = lists(&store).unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.id == shortcut_id("s", "feed/1")));
        assert!(entries.iter().all(|entry| entry.title.len() <= 160));
        assert!(
            serde_json::to_vec(&serde_json::json!({"lists": entries}))
                .unwrap()
                .len()
                <= 16 * 1024
        );
    }

    #[test]
    fn skips_nonfitting_shortcuts_but_keeps_later_small_ones() {
        let mut store = Store::open_in_memory("account").unwrap();
        let subs: Vec<_> = (0..61)
            .map(|i| Subscription {
                id: format!("feed/{i}"),
                title: if i == 60 {
                    "z".into()
                } else {
                    "\"".repeat(106)
                },
                url: String::new(),
                html_url: String::new(),
                sort_id: String::new(),
                first_item_usec: 0,
                folders: vec![],
            })
            .collect();
        store.replace_subscriptions(&subs).unwrap();
        let entries = lists(&store).unwrap();
        assert!(entries.len() < 64);
        assert!(!entries
            .iter()
            .any(|entry| entry.id == shortcut_id("s", "feed/9")));
        assert!(entries
            .iter()
            .any(|entry| entry.id == shortcut_id("s", "feed/60")));
        assert!(
            serde_json::to_vec(&serde_json::json!({"lists": entries}))
                .unwrap()
                .len()
                <= 16 * 1024
        );
    }

    #[test]
    fn catalog_pages_search_and_validate() {
        let mut store = Store::open_in_memory("account").unwrap();
        let device = Device {
            id: "0123456789abcdef".into(),
        };
        for n in 1..=9 {
            let article = inoink::store::ArticleRecord {
                id: n,
                title: if n == 9 {
                    " \n".into()
                } else {
                    format!("Title {n}")
                },
                origin_title: "Source\nname".into(),
                timestamp_usec: 10,
                summary_html: "words here".into(),
                ..Default::default()
            };
            store.upsert_article(&article, 0).unwrap();
            store
                .publish_version(
                    ArticleId(n),
                    "r",
                    "h",
                    "d",
                    1,
                    "needle",
                    "searchable",
                    inoink::model::DownloadState::Complete,
                )
                .unwrap();
        }
        let query = |offset, limit| CatalogQuery {
            list: Some("unread".into()),
            offset,
            limit,
            ..Default::default()
        };
        let first = catalog(&store, &device, query(0, 8)).unwrap();
        let last = catalog(&store, &device, query(8, 8)).unwrap();
        assert_eq!((first.len(), last.len()), (8, 1));
        assert_eq!(first[0].title, "Untitled article");
        assert!(first[0].author.starts_with("Source name"));
        assert_eq!(parse_book_id(&device, &first[0].id), Some(ArticleId(9)));
        assert_eq!(
            catalog(
                &store,
                &device,
                CatalogQuery {
                    q: Some("needle".into()),
                    limit: 17,
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            9
        );
        assert!(matches!(
            catalog(&store, &device, query(0, 0)),
            Err(CatalogError::Invalid)
        ));
        assert!(matches!(
            catalog(
                &store,
                &device,
                CatalogQuery {
                    list: Some("missing".into()),
                    limit: 1,
                    ..Default::default()
                }
            ),
            Err(CatalogError::NotFound)
        ));
    }

    #[test]
    fn list_index_is_ordered_capped_and_resolves_only_visible_shortcuts() {
        let mut store = Store::open_in_memory("account").unwrap();
        let subs: Vec<_> = (0..70)
            .map(|i| Subscription {
                id: format!("feed/{i}"),
                title: format!("Feed {i:02}"),
                url: String::new(),
                html_url: String::new(),
                sort_id: String::new(),
                first_item_usec: 0,
                folders: vec![],
            })
            .collect();
        store.replace_subscriptions(&subs).unwrap();
        let entries = index(&store).unwrap();
        assert_eq!(entries.len(), 64);
        assert_eq!(entries[0].0.id, "unread");
        assert_eq!(entries[1].0.id, "later");
        assert_eq!(entries[2].0.id, "archive");
        assert_eq!(entries[3].0.id, shortcut_id("s", "feed/0"));
        assert!(entries
            .iter()
            .all(|(list, _)| list.id != shortcut_id("s", "feed/69")));
        assert!(
            serde_json::to_vec(&serde_json::json!({"lists": lists(&store).unwrap()}))
                .unwrap()
                .len()
                <= 16 * 1024
        );
    }
}
