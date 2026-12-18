use inoink::error::Error;
use inoink::model::*;
use inoink::store::*;
use tempfile::tempdir;

#[test]
fn web_page_queue_and_ack_are_durable_and_account_scoped() {
    use std::collections::BTreeSet;
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut a = Store::open(&path, "a").unwrap();
    let mut b = Store::open(&path, "b").unwrap();
    let op = a.enqueue_org("save_web_page", r#"{"url":" HTTPS://Example.com/path#one "}"#).unwrap();
    assert_eq!(op, a.enqueue_org("save_web_page", r#"{"url":"https://example.com/path#two"}"#).unwrap());
    assert_ne!(op, b.enqueue_org("save_web_page", r#"{"url":"https://example.com/path"}"#).unwrap());
    assert!(!b.claim_org(op).unwrap());
    assert!(a.claim_org(op).unwrap());
    assert!(!a.claim_org(op).unwrap());
    assert_eq!(op, a.enqueue_org("save_web_page", r#"{"url":"https://example.com/path"}"#).unwrap());
    a.recover_org().unwrap();
    assert_eq!(op, a.enqueue_org("save_web_page", r#"{"url":"https://example.com/path"}"#).unwrap());
    assert!(b.acknowledge_web_page_save(op, id(1)).is_err());
    a.set_meta("saved_web_pages_contents_cursor", "cursor").unwrap();
    a.set_meta("progress_refreshed", "10").unwrap();
    a.set_meta("last_cycle", "10").unwrap();
    a.set_meta("saved_web_pages_contents_refreshed", "10").unwrap();
    a.set_web_pages_pending_contents(&BTreeSet::from([id(2)])).unwrap();
    a.acknowledge_web_page_save(op, id(1)).unwrap();
    assert!(a.org_ops().unwrap().is_empty());
    for key in ["progress_refreshed", "last_cycle", "saved_web_pages_contents_refreshed"] {
        assert_eq!(a.get_meta(key).unwrap().as_deref(), Some("0"));
    }
    assert_eq!(a.get_meta("saved_web_pages_contents_cursor").unwrap(), None);
    drop(a);
    let mut a = Store::open(&path, "a").unwrap();
    assert_eq!(a.web_pages_pending_contents().unwrap(), BTreeSet::from([id(1), id(2)]));
    assert!(b.web_pages_pending_contents().unwrap().is_empty());
    let op = a.enqueue_org("save_web_page", r#"{"url":"https://example.com/other"}"#).unwrap();
    a.set_meta("saved_web_pages_pending_contents", "invalid").unwrap();
    assert!(matches!(a.acknowledge_web_page_save(op, id(3)), Err(Error::Data(_))));
    assert_eq!(a.org_ops().unwrap().len(), 1);
    assert!(a.enqueue_org("save_web_page", r#"{"url":"file:///secret"}"#).is_err());
}

fn rec(id: u64, ts: i64, cats: &[&str]) -> ArticleRecord {
    ArticleRecord {
        id,
        title: format!("Article {id}"),
        origin_stream: "feed/https://example.org/rss".into(),
        origin_title: "Example".into(),
        timestamp_usec: ts,
        summary_html: format!("<p>body {id}</p>"),
        raw_json: "{}".into(),
        categories: cats.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn store() -> Store {
    Store::open_in_memory("acct").unwrap()
}

const STARRED: &str = "user/1/state/com.google/starred";
const READ: &str = "user/1/state/com.google/read";

fn id(n: u64) -> ArticleId {
    ArticleId(n)
}

#[test]
fn intent_is_durable_before_success_and_survives_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
        let r = s.apply_intent(id(1), &Membership::Starred, false).unwrap();
        assert!(r.pending);
        // The commit is visible to a second connection immediately (durable, not cached).
        let other = Store::open(&path, "acct").unwrap();
        assert!(!other.effective(id(1), &Membership::Starred).unwrap());
        assert_eq!(other.remote(id(1), &Membership::Starred).unwrap(), Some(true));
    }
    let s = Store::open(&path, "acct").unwrap();
    assert_eq!(s.pending_for(id(1)).unwrap(), vec![(Membership::Starred, false)]);
}

#[test]
fn archive_unstars_without_touching_read_but_mark_read_preserves_star() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    s.upsert_article(&rec(2, 20, &[STARRED]), 0).unwrap();
    s.archive(id(1)).unwrap();
    assert!(!s.effective(id(1), &Membership::Read).unwrap());
    assert!(!s.effective(id(1), &Membership::Starred).unwrap());
    assert!(s.effective(id(1), &Membership::Archived).unwrap());
    s.apply_intent(id(2), &Membership::Read, true).unwrap();
    assert!(s.effective(id(2), &Membership::Read).unwrap());
    assert!(s.effective(id(2), &Membership::Starred).unwrap());
}

#[test]
fn undo_before_and_after_acknowledgement() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    // Before acknowledgement: collapses back to the server state, nothing left to send.
    let u = s.archive(id(1)).unwrap();
    s.undo(u).unwrap();
    assert_eq!(s.pending_count().unwrap(), 0);
    assert!(s.effective(id(1), &Membership::Starred).unwrap());
    assert!(!s.effective(id(1), &Membership::Read).unwrap());
    assert!(s.undo(u).is_err(), "undo is single use");

    // After acknowledgement: undo is a durable compensating change that must be sent.
    let u = s.archive(id(1)).unwrap();
    for b in s.begin_send(100).unwrap() {
        s.acknowledge(&b).unwrap();
    }
    assert_eq!(s.pending_count().unwrap(), 0);
    s.undo(u).unwrap();
    assert!(s.effective(id(1), &Membership::Starred).unwrap());
    assert!(!s.effective(id(1), &Membership::Read).unwrap());
    assert_eq!(s.pending_count().unwrap(), 2);
    assert!(!s.effective(id(1), &Membership::Archived).unwrap());
}

#[test]
fn archive_pair_stays_together_with_other_changes() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED, "user/1/label/x"]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Read, true).unwrap();
    s.apply_intent(id(1), &Membership::Label("x".into()), false).unwrap();
    s.archive(id(1)).unwrap();
    let batches = s.begin_send(100).unwrap();
    assert!(batches.iter().any(|b| b.add == Some(Membership::Archived) && b.remove == Some(Membership::Starred)));
    assert!(
        batches.iter().all(|b| b.remove != Some(Membership::Starred) || b.add == Some(Membership::Archived)),
        "the star is never removed on its own"
    );
}

#[test]
fn saving_an_archived_article_restores_it_in_one_request() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    let start = s.seq().unwrap();
    s.observe(id(1), &Membership::Archived, true, start).unwrap();
    assert!(s.effective(id(1), &Membership::Archived).unwrap());
    s.apply_intent(id(1), &Membership::Starred, true).unwrap();
    assert!(!s.effective(id(1), &Membership::Archived).unwrap());
    let b = s.begin_send(100).unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!((b[0].add.clone(), b[0].remove.clone()), (Some(Membership::Starred), Some(Membership::Archived)));
    s.acknowledge(&b[0]).unwrap();
    assert_eq!(s.remote(id(1), &Membership::Archived).unwrap(), Some(false));
}

#[test]
fn unarchive_and_undo() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    let start = s.seq().unwrap();
    s.observe(id(1), &Membership::Archived, true, start).unwrap();
    let u = s.unarchive(id(1)).unwrap();
    assert!(!s.effective(id(1), &Membership::Archived).unwrap());
    s.undo(u).unwrap();
    assert!(s.effective(id(1), &Membership::Archived).unwrap());
    assert_eq!(s.pending_count().unwrap(), 0);
}

#[test]
fn observing_archived_unstars_and_starred_unarchives() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    let start = s.seq().unwrap();
    s.observe(id(1), &Membership::Archived, true, start).unwrap();
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(false));
    let start = s.seq().unwrap();
    s.observe(id(1), &Membership::Starred, true, start).unwrap();
    assert_eq!(s.remote(id(1), &Membership::Archived).unwrap(), Some(false));
}

#[test]
fn archived_progress_survives_a_starred_listing() {
    let mut s = store();
    for n in [1, 2] {
        let mut r = rec(n, n as i64, &[STARRED]);
        r.saved_progress = Some(SavedProgress { kind: SavedKind::Article, length_secs: None, percent: 50, finished: false });
        s.upsert_article(&r, 0).unwrap();
    }
    let start = s.seq().unwrap();
    s.observe(id(1), &Membership::Archived, true, start).unwrap();
    s.reset_saved_progress_except(&Default::default()).unwrap();
    assert!(s.saved_progress(id(1)).unwrap().is_some(), "archived keeps its progress");
    assert!(s.saved_progress(id(2)).unwrap().is_none());
}

#[test]
fn repeated_toggles_collapse_to_final_intent() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    for i in 0..9 {
        s.apply_intent(id(1), &Membership::Starred, i % 2 == 0).unwrap();
    }
    // Nine toggles, last value true (i=8): one pending intent.
    assert_eq!(s.pending_for(id(1)).unwrap(), vec![(Membership::Starred, true)]);
    s.apply_intent(id(1), &Membership::Starred, false).unwrap();
    assert_eq!(s.pending_count().unwrap(), 0, "back to server state: nothing to send");
}

#[test]
fn change_during_flight_is_not_lost_by_acknowledgement() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Starred, true).unwrap();
    let batches = s.begin_send(100).unwrap();
    assert_eq!(batches.len(), 1);
    // While the request is in flight the user flips it back.
    s.apply_intent(id(1), &Membership::Starred, false).unwrap();
    s.acknowledge(&batches[0]).unwrap();
    // Server now has starred=true; the newer local value must remain pending.
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(true));
    assert_eq!(s.pending_for(id(1)).unwrap(), vec![(Membership::Starred, false)]);
    assert!(!s.effective(id(1), &Membership::Starred).unwrap());
    let again = s.begin_send(100).unwrap();
    assert_eq!(again.len(), 1);
    assert!(!again[0].entries[0].2);
}

#[test]
fn lost_response_is_safe_to_retry() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Read, true).unwrap();
    let b = s.begin_send(100).unwrap();
    // Request reached the server but the response was lost: we release and resend.
    s.release(&b[0]).unwrap();
    let b2 = s.begin_send(100).unwrap();
    assert_eq!(b2, b, "same state setter is resent unchanged");
    s.acknowledge(&b2[0]).unwrap();
    assert_eq!(s.pending_count().unwrap(), 0);
}

#[test]
fn in_flight_recovered_after_crash() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
        s.apply_intent(id(1), &Membership::Read, true).unwrap();
        assert_eq!(s.begin_send(10).unwrap().len(), 1);
        assert!(s.begin_send(10).unwrap().is_empty(), "already in flight");
    }
    let mut s = Store::open(&path, "acct").unwrap();
    assert_eq!(s.recover_in_flight().unwrap(), 1);
    assert_eq!(s.begin_send(10).unwrap().len(), 1);
}

#[test]
fn archive_is_one_request_and_tags_are_independent() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    s.upsert_article(&rec(2, 20, &[STARRED, "user/1/label/keep"]), 0).unwrap();
    s.archive(id(1)).unwrap();
    s.archive(id(2)).unwrap();
    let batches = s.begin_send(100).unwrap();
    assert_eq!(batches.len(), 1, "both Archives share one add-archived/remove-star request");
    assert_eq!(batches[0].add, Some(Membership::Archived));
    assert_eq!(batches[0].remove, Some(Membership::Starred));
    assert_eq!(batches[0].articles(), vec![id(1), id(2)]);

    // Adding one tag leaves unrelated memberships alone.
    s.apply_intent(id(2), &Membership::Label("new".into()), true).unwrap();
    assert!(s.effective(id(2), &Membership::Label("keep".into())).unwrap());
    let b = s.begin_send(100).unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].add, Some(Membership::Label("new".into())));
    assert_eq!(b[0].remove, None);
}

#[test]
fn batches_are_bounded() {
    let mut s = store();
    for n in 1..=5 {
        s.upsert_article(&rec(n, n as i64, &[]), 0).unwrap();
        s.apply_intent(id(n), &Membership::Starred, true).unwrap();
    }
    let b = s.begin_send(2).unwrap();
    assert_eq!(b.iter().map(|b| b.articles().len()).collect::<Vec<_>>(), vec![2, 2, 1]);
}

#[test]
fn bulk_selection_is_frozen_and_ignores_new_arrivals() {
    let mut s = store();
    for n in 1..=3 {
        s.upsert_article(&rec(n, n as i64, &[]), 0).unwrap();
    }
    let q = ArticleQuery { collection: Some(Collection::Unread), ..Default::default() };
    let sel = s.freeze_selection(&q).unwrap();
    assert_eq!(sel.articles.len(), 3);
    // New articles arrive after the selection was shown.
    s.upsert_article(&rec(4, 4, &[]), 0).unwrap();
    s.upsert_article(&rec(5, 5, &[]), 0).unwrap();
    assert_eq!(s.apply_bulk(&sel, BulkAction::MarkRead).unwrap(), 3);
    assert!(s.effective(id(3), &Membership::Read).unwrap());
    assert!(!s.effective(id(4), &Membership::Read).unwrap());
    assert!(!s.effective(id(5), &Membership::Read).unwrap());
    assert!(s.freeze_ids(&vec![ArticleId(1); BULK_LIMIT + 1]).is_err());
}

#[test]
fn seen_keeps_the_first_time_and_new_follows_the_visit() {
    let mut s = store();
    for n in 1..=3 {
        s.upsert_article(&rec(n, n as i64, &[]), 0).unwrap();
    }
    s.mark_seen(&[id(1)], 100).unwrap();
    s.mark_seen(&[id(1), id(2)], 200).unwrap();
    assert_eq!(s.seen_at(id(1)).unwrap(), Some(100), "the first time is kept");
    assert_eq!(s.seen_at(id(2)).unwrap(), Some(200));
    assert_eq!(s.seen_at(id(3)).unwrap(), None);
    let new_of = |s: &Store| -> Vec<(u64, bool)> {
        let q = ArticleQuery { visit_start_usec: 150, ..Default::default() };
        let mut v: Vec<(u64, bool)> = s.query_articles(&q).unwrap().items.iter().map(|i| (i.id.0, i.new)).collect();
        v.sort();
        v
    };
    // Seen before the visit: not new. Seen during it or never: new.
    assert_eq!(new_of(&s), vec![(1, false), (2, true), (3, true)]);
    s.apply_intent(id(3), &Membership::Read, true).unwrap();
    assert_eq!(new_of(&s), vec![(1, false), (2, true), (3, false)], "read is never new");
    let q = ArticleQuery { group: ArticleGroup::New, sort: ArticleSort::Newest, visit_start_usec: 150, ..Default::default() };
    let order: Vec<u64> = s.query_articles(&q).unwrap().items.iter().map(|i| i.id.0).collect();
    assert_eq!(order, vec![2, 3, 1]);
}

#[test]
fn seen_unmarked_ids_are_seen_unread_and_unstarred() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[]), 0).unwrap();
    s.upsert_article(&rec(2, 2, &[STARRED]), 0).unwrap();
    s.upsert_article(&rec(3, 3, &[READ]), 0).unwrap();
    s.upsert_article(&rec(4, 4, &[]), 0).unwrap();
    s.mark_seen(&[id(1), id(2), id(3)], 10).unwrap();
    assert_eq!(s.seen_unmarked_ids(&ArticleQuery::default(), 10).unwrap(), vec![id(1)]);
    let other = ArticleQuery { collection: Some(Collection::Feed(StreamId::new("feed/other"))), ..Default::default() };
    assert!(s.seen_unmarked_ids(&other, 10).unwrap().is_empty());
}

#[test]
fn bulk_actions_can_be_undone_once() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[]), 0).unwrap();
    s.upsert_article(&rec(2, 2, &[READ]), 0).unwrap();
    s.upsert_article(&rec(3, 3, &[]), 0).unwrap();
    let sel = s.freeze_ids(&[id(1), id(2), id(3)]).unwrap();
    assert!(s.undo_bulk(sel.id).is_err(), "nothing applied yet");
    assert_eq!(s.apply_bulk(&sel, BulkAction::MarkRead).unwrap(), 3);
    s.undo_bulk(sel.id).unwrap();
    assert!(!s.effective(id(1), &Membership::Read).unwrap());
    assert!(s.effective(id(2), &Membership::Read).unwrap(), "it was read before");
    assert!(!s.effective(id(3), &Membership::Read).unwrap());
    assert!(s.undo_bulk(sel.id).is_err(), "only once");
    let star = s.freeze_ids(&[id(1)]).unwrap();
    s.apply_bulk(&star, BulkAction::Star).unwrap();
    assert!(s.effective(id(1), &Membership::Starred).unwrap());
    s.undo_bulk(star.id).unwrap();
    assert!(!s.effective(id(1), &Membership::Starred).unwrap());
}

#[test]
fn bulk_archive_and_undo_restore_read_later() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[STARRED]), 0).unwrap();
    s.upsert_article(&rec(2, 2, &[STARRED]), 0).unwrap();
    let sel = s.freeze_ids(&[id(1), id(2)]).unwrap();
    assert_eq!(s.apply_bulk(&sel, BulkAction::Archive).unwrap(), 2);
    for n in [1, 2] {
        assert!(s.effective(id(n), &Membership::Archived).unwrap());
        assert!(!s.effective(id(n), &Membership::Starred).unwrap());
    }
    s.undo_bulk(sel.id).unwrap();
    for n in [1, 2] {
        assert!(!s.effective(id(n), &Membership::Archived).unwrap());
        assert!(s.effective(id(n), &Membership::Starred).unwrap());
    }
}

#[test]
fn bulk_save_on_archived_rows_undoes_back_to_the_archive() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Starred, true).unwrap();
    s.archive(id(1)).unwrap();
    let sel = s.freeze_ids(&[id(1)]).unwrap();
    s.apply_bulk(&sel, BulkAction::Star).unwrap();
    assert!(s.effective(id(1), &Membership::Starred).unwrap());
    assert!(!s.effective(id(1), &Membership::Archived).unwrap());
    s.undo_bulk(sel.id).unwrap();
    assert!(s.effective(id(1), &Membership::Archived).unwrap());
    assert!(!s.effective(id(1), &Membership::Starred).unwrap());
}

#[test]
fn stale_snapshot_cannot_clobber_acknowledged_write() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    let start = s.seq().unwrap();
    // A listing request starts, then a local unstar is acknowledged before its response lands.
    s.apply_intent(id(1), &Membership::Starred, false).unwrap();
    for b in s.begin_send(10).unwrap() {
        s.acknowledge(&b).unwrap();
    }
    // The stale response still says starred.
    s.upsert_article(&rec(1, 10, &[STARRED]), start).unwrap();
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(false));
    // A request started after the acknowledgement is authoritative again.
    let later = s.seq().unwrap();
    s.upsert_article(&rec(1, 10, &[STARRED]), later).unwrap();
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(true));
}

#[test]
fn pending_intent_wins_until_acknowledged_then_remote_wins() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Starred, false).unwrap();
    // Server still reports starred: pending local intent wins in the UI.
    let seq = s.seq().unwrap();
    s.upsert_article(&rec(1, 10, &[STARRED]), seq).unwrap();
    assert!(!s.effective(id(1), &Membership::Starred).unwrap());
    for b in s.begin_send(10).unwrap() {
        s.acknowledge(&b).unwrap();
    }
    // A later observation that the star is back (set elsewhere) wins.
    let seq = s.seq().unwrap();
    s.upsert_article(&rec(1, 10, &[STARRED]), seq).unwrap();
    assert!(s.effective(id(1), &Membership::Starred).unwrap());
}

#[test]
fn reconciliation_never_infers_from_incomplete_listing() {
    let mut s = store();
    for n in 1..=3 {
        s.upsert_article(&rec(n, n as i64, &[STARRED]), 0).unwrap();
    }
    let run = s.begin_reconcile(&Membership::Starred, true).unwrap();
    s.reconcile_page(run, &[id(3)], Some("c1")).unwrap();
    // The listing fails halfway.
    assert!(s.finish_reconciliation(run, false).unwrap().is_empty());
    for n in 1..=3 {
        assert_eq!(s.remote(id(n), &Membership::Starred).unwrap(), Some(true));
    }
    // A complete run proposes candidates; only confirmed ones change, and nothing is deleted.
    let run = s.begin_reconcile(&Membership::Starred, true).unwrap();
    s.reconcile_page(run, &[id(3)], Some("c1")).unwrap();
    let cands = s.finish_reconciliation(run, true).unwrap();
    assert_eq!(cands, vec![id(1), id(2)]);
    assert_eq!(s.resolve_candidates(run, &[id(1)]).unwrap(), 1);
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(false));
    assert_eq!(s.remote(id(2), &Membership::Starred).unwrap(), Some(true));
    assert!(s.has_article(id(1)).unwrap(), "unstarred article is not deleted");
}

#[test]
fn reconciliation_reports_unknown_ids_and_rejects_loops() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[]), 0).unwrap();
    let run = s.begin_reconcile(&Membership::Starred, true).unwrap();
    let unknown = s.reconcile_page(run, &[id(1), id(99)], Some("a")).unwrap();
    assert_eq!(unknown, vec![id(99)]);
    assert_eq!(s.remote(id(1), &Membership::Starred).unwrap(), Some(true));
    assert!(matches!(s.reconcile_page(run, &[id(1)], Some("a")), Err(Error::Data(_))));
    assert!(s.reconcile_page(run, &[id(1)], Some("b")).is_err(), "looped run is abandoned");
}

#[test]
fn acknowledgement_during_reconcile_protects_the_write() {
    let mut s = store();
    s.upsert_article(&rec(1, 1, &[]), 0).unwrap();
    let run = s.begin_reconcile(&Membership::Starred, true).unwrap();
    // Local star acknowledged while the listing is being paged.
    s.apply_intent(id(1), &Membership::Starred, true).unwrap();
    for b in s.begin_send(10).unwrap() {
        s.acknowledge(&b).unwrap();
    }
    s.reconcile_page(run, &[], None).unwrap();
    let cands = s.finish_reconciliation(run, true).unwrap();
    assert!(cands.is_empty(), "fresh acknowledgement is not a removal candidate");
}

#[test]
fn queries_by_collection_and_search() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    s.upsert_article(&rec(2, 20, &[READ]), 0).unwrap();
    s.upsert_article(&rec(3, 30, &["user/1/label/tech"]), 0).unwrap();
    fn ids(s: &Store, c: Collection, unread_only: bool) -> Vec<u64> {
        s.query_articles(&ArticleQuery { collection: Some(c), unread_only, ..Default::default() })
            .unwrap()
            .items
            .iter()
            .map(|i| i.id.0)
            .collect::<Vec<_>>()
    }
    assert_eq!(ids(&s, Collection::Starred, false), vec![1]);
    assert_eq!(ids(&s, Collection::Unread, false), vec![3, 1]);
    assert_eq!(ids(&s, Collection::All, true), vec![3, 1]);
    assert_eq!(ids(&s, Collection::All, false), vec![3, 2, 1]);
    assert_eq!(ids(&s, Collection::Tag("tech".into()), false), vec![3]);
    // Unstarring locally removes it from Starred but not from All.
    s.apply_intent(id(1), &Membership::Starred, false).unwrap();
    assert!(ids(&s, Collection::Starred, false).is_empty());
    assert_eq!(ids(&s, Collection::All, false), vec![3, 2, 1]);
    // Keyset pagination.
    let p = s.query_articles(&ArticleQuery { limit: 2, ..Default::default() }).unwrap();
    assert_eq!(p.items.len(), 2);
    let p2 = s.query_articles(&ArticleQuery { limit: 2, after: p.next, ..Default::default() }).unwrap();
    assert_eq!(p2.items.iter().map(|i| i.id.0).collect::<Vec<_>>(), vec![1]);
    assert!(p2.next.is_none());
}

#[test]
fn offset_windows_match_keyset_for_filters_and_equal_sort_keys() {
    let mut s = store();
    for n in 1..=9 {
        s.upsert_article(&rec(n, 10, if n <= 6 { &[STARRED] } else { &[] }), 0).unwrap();
        s.publish_version(id(n), "r", "h", "d", 1, "Shared", "searchable text", DownloadState::Complete).unwrap();
        if n > 6 {
            s.apply_intent(id(n), &Membership::Archived, true).unwrap();
        }
    }
    for mut q in [
        ArticleQuery::default(),
        ArticleQuery { search: Some("searchable".into()), ..Default::default() },
        ArticleQuery { collection: Some(Collection::Starred), ..Default::default() },
        ArticleQuery { collection: Some(Collection::Archived), ..Default::default() },
    ] {
        q.limit = 2;
        let mut cursor = None;
        let mut offset = 0;
        loop {
            q.after = cursor;
            let keyset = s.query_articles(&q).unwrap();
            let mut offset_query = q.clone();
            offset_query.after = None;
            let window = s.query_articles_at_offset(&offset_query, offset).unwrap();
            assert_eq!(window, keyset);
            offset += window.items.len();
            cursor = keyset.next;
            if cursor.is_none() {
                assert!(s.query_articles_at_offset(&offset_query, offset).unwrap().items.is_empty());
                break;
            }
        }
    }
    let page = s.query_articles(&ArticleQuery { limit: 1, ..Default::default() }).unwrap();
    let q = ArticleQuery { after: page.next, ..Default::default() };
    assert!(matches!(s.query_articles_at_offset(&q, 0), Err(Error::InvalidRequest(_))));
    if usize::BITS > 63 {
        assert!(matches!(s.query_articles_at_offset(&ArticleQuery::default(), usize::MAX), Err(Error::InvalidRequest(_))));
    }
}

#[test]
fn full_text_search_is_unicode_safe_and_injection_proof() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.upsert_article(&rec(2, 20, &[]), 0).unwrap();
    s.publish_version(id(1), "r", "h", "d", 1, "Café résumé", "Über naïve cafe", DownloadState::Complete).unwrap();
    s.publish_version(id(2), "r", "h", "d", 1, "Other", "plain text", DownloadState::TextReady).unwrap();
    let search = |t: &str| {
        s.query_articles(&ArticleQuery { search: Some(t.into()), ..Default::default() })
            .map(|p| p.items.iter().map(|i| i.id.0).collect::<Vec<_>>())
    };
    assert_eq!(search("cafe").unwrap(), vec![1]);
    assert_eq!(search("uber NAIVE").unwrap(), vec![1]);
    // FTS syntax in the input is inert: these must neither error nor match everything.
    assert!(search("\"unbalanced").unwrap().is_empty());
    assert!(search("plain OR text NEAR(").is_ok());
    assert!(search("title:*").unwrap().is_empty());
    assert!(search("   ").unwrap().is_empty());
    assert!(search("); DROP TABLE articles; --").unwrap().is_empty());
    assert!(s.has_article(id(1)).unwrap());
}

#[test]
fn positions_round_trip() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    let p = ReadingPosition { content_hash: "h1".into(), offset: 4242, anchor: "the quick".into(), font_size: Some(10.5) };
    s.save_position(id(1), &p).unwrap();
    assert_eq!(s.position(id(1)).unwrap(), Some(p));
    assert_eq!(s.position(id(2)).unwrap(), None);
}

#[test]
fn accounts_are_isolated() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut a = Store::open(&path, "a").unwrap();
    let mut b = Store::open(&path, "b").unwrap();
    a.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    a.apply_intent(id(1), &Membership::Starred, false).unwrap();
    assert!(!b.has_article(id(1)).unwrap());
    assert_eq!(b.pending_count().unwrap(), 0);
    assert!(b.begin_send(10).unwrap().is_empty());
    b.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    assert!(!b.effective(id(1), &Membership::Starred).unwrap());
    assert_eq!(a.pending_count().unwrap(), 1);
}

#[test]
fn migration_backs_up_and_rejects_newer_schema() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
        assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    }
    // Pretend the database is from an older build (version 1 had no 0002 tables).
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        for t in [
            "DROP TABLE remote_annotations",
            "DROP TABLE highlights",
            "DROP TABLE shares",
            "DROP TABLE discussions",
            "ALTER TABLE articles DROP COLUMN words",
            "DROP TABLE article_fts",
            "DROP TABLE leases",
            "DROP TABLE assets",
            "DROP TABLE content_versions",
            "DROP TABLE org_ops",
            "DROP TABLE stream_order",
            "DROP TABLE unread_counts",
            "DROP TABLE tags",
            "DROP TABLE subscription_folders",
            "DROP TABLE subscriptions",
            "DROP TABLE seen",
            "DROP TABLE bulk_applied",
            "DROP TABLE bulk_prev",
        ] {
            c.execute_batch(t).unwrap();
        }
        c.pragma_update(None, "user_version", 1).unwrap();
    }
    {
        let s = Store::open(&path, "acct").unwrap();
        assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(s.has_article(id(1)).unwrap(), "data survives migration");
    }
    assert!(dir.path().join("db.bak-v1").exists(), "consistent backup taken before migrating");

    // A database from a newer build is refused, untouched.
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
    }
    assert!(matches!(Store::open(&path, "acct"), Err(Error::Storage(_))));
}

#[test]
fn failed_migration_rolls_back() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        // A conflicting object makes migration 1 fail midway.
        c.execute_batch("CREATE TABLE sync_tokens(x)").unwrap();
    }
    assert!(Store::open(&path, "acct").is_err());
    let c = rusqlite::Connection::open(&path).unwrap();
    let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(v, 0);
    let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name='articles'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0, "partial schema was rolled back");
}

#[test]
fn disk_full_leaves_no_partial_change() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut s = Store::open(&path, "acct").unwrap();
    s.upsert_article(&rec(1, 10, &[STARRED]), 0).unwrap();
    let pages: i64 = s.conn().pragma_query_value(None, "page_count", |r| r.get(0)).unwrap();
    s.conn().pragma_update(None, "max_page_count", pages).unwrap();
    // Done writes two intents and an undo row; if the database is full none may persist.
    let mut failed = false;
    for n in 2..400 {
        if s.upsert_article(&rec(n, n as i64, &[STARRED]), 0).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "database should have filled");
    let before = s.pending_count().unwrap();
    for n in 1..50 {
        if s.archive(id(n)).is_err() {
            assert_eq!(s.pending_count().unwrap() % 2, 0, "a failed Done leaves no half-applied pair");
            break;
        }
    }
    let _ = before;
    s.conn().pragma_update(None, "max_page_count", 1_000_000).unwrap();
    assert!(s.archive(id(1)).is_ok(), "recovers once space returns");
}

fn words_of(s: &Store, n: u64) -> u32 {
    let page = s.query_articles(&ArticleQuery::default()).unwrap();
    page.items.iter().find(|i| i.id == id(n)).unwrap().words
}

#[test]
fn words_follow_summary_then_published_text() {
    let mut s = store();
    let mut r = rec(1, 10, &[]);
    r.summary_html = "<p>one two three</p>".into();
    let seq = s.seq().unwrap();
    s.upsert_article(&r, seq).unwrap();
    assert_eq!(words_of(&s, 1), 3);
    let body = vec!["word"; 500].join(" ");
    s.publish_version(id(1), "raw", "hash", "d/1", 10, "T", &body, DownloadState::Complete).unwrap();
    assert_eq!(words_of(&s, 1), 500);
    let seq = s.seq().unwrap();
    s.upsert_article(&r, seq).unwrap();
    assert_eq!(words_of(&s, 1), 500);
}

#[test]
fn backfill_words_recomputes() {
    let mut s = store();
    let mut r = rec(2, 10, &[]);
    r.summary_html = "<p>a b c d</p>".into();
    let seq = s.seq().unwrap();
    s.upsert_article(&r, seq).unwrap();
    s.conn().execute("UPDATE articles SET words=0", []).unwrap();
    assert_eq!(words_of(&s, 2), 0);
    assert_eq!(s.backfill_words().unwrap(), 1);
    assert_eq!(words_of(&s, 2), 4);
}

fn sorted_store() -> Store {
    let mut s = store();
    // (id, published, title, source, words)
    let data: [(u64, i64, &str, &str, usize); 6] = [
        (1, 1000, "delta", "Zeta Blog", 0),
        (2, 2000, "Alpha", "alpha site", 1),
        (3, 3000, "charlie", "Zeta Blog", 5),
        (4, 4000, "Bravo", "alpha site", 20),
        (5, 5000, "echo", "Zeta Blog", 50),
        (6, 6000, "Foxtrot", "alpha site", 50),
    ];
    for (n, published, title, source, words) in data {
        let mut r = rec(n, n as i64 * 10, &[]);
        r.published = published;
        r.title = title.into();
        r.origin_title = source.into();
        r.summary_html = format!("<p>{}</p>", vec!["w"; words].join(" "));
        let seq = s.seq().unwrap();
        s.upsert_article(&r, seq).unwrap();
    }
    s.apply_intent(id(2), &Membership::Read, true).unwrap();
    s.apply_intent(id(5), &Membership::Read, true).unwrap();
    s
}

fn order(s: &Store, group: ArticleGroup, sort: ArticleSort, limit: usize) -> Vec<u64> {
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let q = ArticleQuery { group, sort, limit, after: after.clone(), ..Default::default() };
        let page = s.query_articles(&q).unwrap();
        out.extend(page.items.iter().map(|i| i.id.0));
        match page.next {
            Some(c) => after = Some(c),
            None => break,
        }
    }
    out
}

#[test]
fn sorts_and_groups_order_and_page_consistently() {
    let s = sorted_store();
    for g in ArticleGroup::FEEDS {
        for so in ArticleSort::FEEDS {
            let full = order(&s, g, so, 100);
            let paged = order(&s, g, so, 2);
            assert_eq!(full, paged, "paging differs for {g:?} {so:?}");
            let mut sorted = full.clone();
            sorted.sort();
            assert_eq!(sorted, vec![1, 2, 3, 4, 5, 6], "{g:?} {so:?}");
        }
    }
    let n = ArticleGroup::None;
    assert_eq!(order(&s, n, ArticleSort::Newest, 100), vec![6, 5, 4, 3, 2, 1]);
    assert_eq!(order(&s, n, ArticleSort::Oldest, 100), vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(order(&s, n, ArticleSort::Shortest, 100), vec![2, 3, 4, 6, 5, 1]);
    assert_eq!(order(&s, n, ArticleSort::Longest, 100), vec![6, 5, 4, 3, 2, 1]);
    assert_eq!(order(&s, n, ArticleSort::Title, 100), vec![2, 4, 3, 1, 5, 6]);
    assert_eq!(order(&s, n, ArticleSort::Source, 100), vec![6, 4, 2, 5, 3, 1]);
    // Unread first: unread (1, 3, 4, 6) before read (2, 5).
    assert_eq!(order(&s, ArticleGroup::Unread, ArticleSort::Newest, 100), vec![6, 4, 3, 1, 5, 2]);
    // By source, oldest first inside each source (case-insensitive source order).
    assert_eq!(order(&s, ArticleGroup::Source, ArticleSort::Oldest, 100), vec![2, 4, 6, 1, 3, 5]);
}

#[test]
fn published_zero_falls_back_to_arrival_time() {
    let mut s = store();
    let mut a = rec(1, 5_000_000_000, &[]);
    a.published = 0;
    let mut b = rec(2, 1_000_000, &[]);
    b.published = 4000;
    for r in [&a, &b] {
        let seq = s.seq().unwrap();
        s.upsert_article(r, seq).unwrap();
    }
    // Arrival time 5000 s beats published 4000.
    assert_eq!(order(&s, ArticleGroup::None, ArticleSort::Newest, 100), vec![1, 2]);
}

fn rec_with(id: u64, raw: serde_json::Value) -> ArticleRecord {
    ArticleRecord { raw_json: raw.to_string(), ..rec(id, 10, &[]) }
}

fn ann(id: i64, start: i64, end: i64, text: &str, note: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "start": start, "end": end, "text": text, "note": note, "added_on": 1700000000})
}

#[test]
fn annotations_are_stored_and_replaced() {
    let mut s = store();
    s.upsert_article(&rec_with(1, serde_json::json!({"annotations": [ann(2, 50, 60, "b", ""), ann(1, 5, 9, "a", "note")]})), 0).unwrap();
    let list = s.remote_annotations(id(1)).unwrap();
    assert_eq!(list.iter().map(|a| a.id).collect::<Vec<_>>(), vec![1, 2], "text order");
    assert_eq!((list[0].start, list[0].end, list[0].note.as_str()), (5, 9, "note"));
    s.upsert_article(&rec_with(1, serde_json::json!({"annotations": [ann(2, 50, 60, "b", "")]})), 0).unwrap();
    assert_eq!(s.remote_annotations(id(1)).unwrap().len(), 1);
    s.upsert_article(&rec_with(1, serde_json::json!({"annotations": []})), 0).unwrap();
    assert!(s.remote_annotations(id(1)).unwrap().is_empty());
}

#[test]
fn annotations_untouched_without_key() {
    let mut s = store();
    s.upsert_article(&rec_with(1, serde_json::json!({"annotations": [ann(1, 5, 9, "a", "")]})), 0).unwrap();
    s.upsert_article(&rec_with(1, serde_json::json!({})), 0).unwrap();
    assert_eq!(s.remote_annotations(id(1)).unwrap().len(), 1, "an object fetched without annotations says nothing");
}

#[test]
fn clearing_keeps_only_listed_articles() {
    let mut s = store();
    for n in 1..=3u64 {
        s.upsert_article(&rec_with(n, serde_json::json!({"annotations": [ann(n as i64, 1, 2, "x", "")]})), 0).unwrap();
    }
    let keep: std::collections::BTreeSet<ArticleId> = [id(2)].into_iter().collect();
    assert_eq!(s.clear_remote_annotations_except(&keep).unwrap(), 2);
    assert!(s.remote_annotations(id(1)).unwrap().is_empty());
    assert_eq!(s.remote_annotations(id(2)).unwrap().len(), 1);
}

#[test]
fn migration_copies_annotations() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    }
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("DROP TABLE remote_annotations; DROP TABLE highlights;").unwrap();
        let raw = serde_json::json!({"annotations": [ann(7, 3, 8, "hello", "n")]}).to_string();
        c.execute("UPDATE articles SET raw_json=?1 WHERE id=1", [raw]).unwrap();
        c.pragma_update(None, "user_version", 5).unwrap();
    }
    let s = Store::open(&path, "acct").unwrap();
    let list = s.remote_annotations(id(1)).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].id, list[0].start, list[0].end, list[0].text.as_str(), list[0].note.as_str()), (7, 3, 8, "hello", "n"));
}

#[test]
fn migration_decodes_entities_in_titles() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    }
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute("UPDATE articles SET title='Fine&mdash;Eventually.', origin_title='A &amp; B' WHERE id=1", []).unwrap();
        c.execute_batch(DROP_HIGHLIGHT_STYLES).unwrap();
        c.pragma_update(None, "user_version", 6).unwrap();
    }
    let s = Store::open(&path, "acct").unwrap();
    let r = s.article_record(id(1)).unwrap().unwrap();
    assert_eq!(r.title, "Fine\u{2014}Eventually.");
    assert_eq!(r.origin_title, "A & B");
}

#[test]
fn full_text_mode_and_learning_are_stored() {
    let s = store();
    let f = "feed/x";
    assert_eq!(s.feed_full_text(f).unwrap(), FeedFullText { mode: FullText::Auto, tries: 0, gains: 0 });
    s.record_full_text_try(f, true).unwrap();
    s.record_full_text_try(f, false).unwrap();
    let ff = s.feed_full_text(f).unwrap();
    assert_eq!((ff.tries, ff.gains), (2, 1));
    s.set_full_text_mode(f, FullText::Never).unwrap();
    assert_eq!(s.feed_full_text(f).unwrap(), FeedFullText { mode: FullText::Never, tries: 2, gains: 1 });
}

fn hl(uid: &str, article: u64, exact: &str, start: i64) -> inoink::highlight::Highlight {
    inoink::highlight::Highlight {
        uid: uid.into(),
        article: id(article),
        quote: inoink::highlight::TextQuote { exact: exact.into(), prefix: "before".into(), suffix: "after".into() },
        note: String::new(),
        content_hash: "h1".into(),
        start_loc: start,
        end_loc: start + 5,
        created: 100,
        modified: 100,
        deleted: false,
        style: Default::default(),
        color: Default::default(),
    }
}

#[test]
fn highlights_crud_tombstones_and_exports() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.insert_highlight(&hl("b", 1, "second", 40)).unwrap();
    s.insert_highlight(&hl("a", 1, "first", 5)).unwrap();
    let list = s.highlights(id(1)).unwrap();
    assert_eq!(list.iter().map(|h| h.uid.as_str()).collect::<Vec<_>>(), vec!["a", "b"], "text order");
    assert_eq!((list[0].quote.prefix.as_str(), list[0].quote.suffix.as_str()), ("before", "after"));

    s.set_highlight_note("a", "my note", 200).unwrap();
    let a = &s.highlights(id(1)).unwrap()[0];
    assert_eq!((a.note.as_str(), a.modified), ("my note", 200));

    s.set_highlight_anchor("a", "h2", 7, 12).unwrap();
    let a = &s.highlights(id(1)).unwrap()[0];
    assert_eq!((a.content_hash.as_str(), a.start_loc, a.end_loc, a.modified), ("h2", 7, 12, 200), "anchoring is not an edit");

    let ex = s.highlight_exports().unwrap();
    assert_eq!(ex.len(), 2);
    assert_eq!(ex[0].article, id(1).to_long());
    assert_eq!(ex[0].text, "first");
    assert_eq!(ex[0].title, "Article 1");
    assert_eq!(s.highlight_accounts().unwrap(), vec!["acct".to_string()]);

    s.delete_highlight("b", 300).unwrap();
    assert_eq!(s.highlights(id(1)).unwrap().len(), 1);
    assert_eq!(s.highlight_exports().unwrap().len(), 1);
    let (deleted, modified): (i64, i64) =
        s.conn().query_row("SELECT deleted,modified FROM highlights WHERE uid='b'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((deleted, modified), (1, 300), "the tombstone stays");
}

/// Version 11 added these columns: a database rewound to an older version must not have them.
const DROP_HIGHLIGHT_STYLES: &str = "ALTER TABLE highlights DROP COLUMN style; ALTER TABLE highlights DROP COLUMN color;";

#[test]
fn highlight_style_and_colour_round_trip() {
    use inoink::highlight::{HighlightColor, HighlightStyle};
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    let mut h = hl("a", 1, "dotted", 5);
    h.style = HighlightStyle::Dotted;
    h.color = HighlightColor::Pink;
    s.insert_highlight(&h).unwrap();
    let got = &s.highlights(id(1)).unwrap()[0];
    assert_eq!((got.style, got.color), (HighlightStyle::Dotted, HighlightColor::Pink));

    s.set_highlight_style("a", HighlightStyle::Underline, HighlightColor::Blue, 500).unwrap();
    let got = &s.highlights(id(1)).unwrap()[0];
    assert_eq!((got.style, got.color, got.modified), (HighlightStyle::Underline, HighlightColor::Blue, 500), "a change is an edit");
    let ex = &s.highlight_exports().unwrap()[0];
    assert_eq!((ex.style, ex.color), (HighlightStyle::Underline, HighlightColor::Blue));
}

#[test]
fn highlights_from_before_styles_stay_gray_shading() {
    use inoink::highlight::{HighlightColor, HighlightStyle};
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    }
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(DROP_HIGHLIGHT_STYLES).unwrap();
        c.execute_batch("INSERT INTO highlights(account,uid,article,exact,created,modified) VALUES('acct','old',1,'old words',1,1)")
            .unwrap();
        c.pragma_update(None, "user_version", 10).unwrap();
    }
    let s = Store::open(&path, "acct").unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    let got = &s.highlights(id(1)).unwrap()[0];
    assert_eq!((got.uid.as_str(), got.style, got.color), ("old", HighlightStyle::Shaded, HighlightColor::Gray));
}

#[test]
fn highlights_survive_clear_content() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.insert_highlight(&hl("a", 1, "kept", 5)).unwrap();
    s.clear_content(id(1)).unwrap();
    assert_eq!(s.highlights(id(1)).unwrap().len(), 1);
}

fn starred_rec(id: u64, ts: i64, saved_at: Option<i64>, progress: Option<(u8, bool)>) -> ArticleRecord {
    ArticleRecord {
        saved_at,
        saved_progress: progress.map(|(percent, finished)| SavedProgress {
            kind: SavedKind::Article,
            length_secs: Some(600),
            percent,
            finished,
        }),
        ..rec(id, ts, &[STARRED])
    }
}

fn saved(s: &Store, filter: ProgressFilter, sort: ArticleSort) -> Vec<ArticleSummary> {
    let q = ArticleQuery {
        collection: Some(Collection::Starred),
        progress: filter,
        sort,
        limit: 50,
        visit_start_usec: 1,
        ..Default::default()
    };
    s.query_articles(&q).unwrap().items
}

#[test]
fn saved_progress_is_stored_and_merged() {
    let mut s = store();
    s.upsert_article(&starred_rec(1, 10, Some(100), Some((40, false))), 0).unwrap();
    let a = saved(&s, ProgressFilter::All, ArticleSort::Saved).remove(0);
    assert_eq!((a.progress, a.finished, a.saved_at, a.length_secs, a.kind), (40, false, 100, 600, Some(SavedKind::Article)));
    assert!(!a.new, "started elsewhere counts as seen");
    s.record_local_progress(id(1), 60).unwrap();
    assert_eq!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].progress, 60);
    s.record_local_progress(id(1), 30).unwrap();
    assert_eq!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].progress, 60, "only moves forward");
    s.record_local_progress(id(1), 96).unwrap();
    assert!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].finished);
    assert_eq!(s.local_progress(id(1)).unwrap(), Some(96));
}

#[test]
fn progress_filter_and_saved_sort() {
    let mut s = store();
    s.upsert_article(&starred_rec(1, 10, Some(500), None), 0).unwrap(); // not started
    s.upsert_article(&starred_rec(2, 20, Some(400), Some((30, false))), 0).unwrap(); // in progress
    s.upsert_article(&starred_rec(3, 30, Some(300), Some((100, true))), 0).unwrap(); // finished on the web
    s.upsert_article(&starred_rec(4, 40, None, None), 0).unwrap(); // finished here, saved date unknown
    s.record_local_progress(id(4), 100).unwrap();
    fn ids(s: &Store, f: ProgressFilter) -> Vec<u64> {
        saved(s, f, ArticleSort::Saved).iter().map(|a| a.id.0).collect()
    }
    assert_eq!(ids(&s, ProgressFilter::All), vec![1, 2, 3, 4], "newest saved first, unknown last");
    assert_eq!(
        saved(&s, ProgressFilter::All, ArticleSort::Oldest).iter().map(|a| a.id.0).collect::<Vec<_>>(),
        vec![4, 3, 2, 1],
        "oldest saved first, unknown first"
    );
    assert_eq!(ids(&s, ProgressFilter::Unfinished), vec![1, 2], "the Archive's chip, here on the same data");
    assert_eq!(ids(&s, ProgressFilter::InProgress), vec![2]);
    assert_eq!(ids(&s, ProgressFilter::Finished), vec![3, 4]);
    let q = ArticleQuery { collection: Some(Collection::Starred), progress: ProgressFilter::Finished, ..Default::default() };
    assert_eq!(s.count_articles(&q).unwrap(), 2);
    // Paging through the saved order is stable.
    let q = ArticleQuery { collection: Some(Collection::Starred), sort: ArticleSort::Saved, limit: 2, ..Default::default() };
    let p1 = s.query_articles(&q).unwrap();
    let p2 = s.query_articles(&ArticleQuery { after: p1.next.clone(), ..q }).unwrap();
    let all: Vec<u64> = p1.items.iter().chain(p2.items.iter()).map(|a| a.id.0).collect();
    assert_eq!(all, vec![1, 2, 3, 4]);
    // Unsaved elsewhere, a complete listing forgets Inoreader's progress.
    let listed = std::collections::BTreeSet::from([id(3)]);
    assert_eq!(s.reset_saved_progress_except(&listed).unwrap(), 1);
    assert_eq!(ids(&s, ProgressFilter::InProgress), Vec::<u64>::new());
}

fn kinded_rec(id: u64, saved_at: i64, kind: Option<SavedKind>, percent: u8, finished: bool) -> ArticleRecord {
    ArticleRecord {
        saved_at: Some(saved_at),
        saved_progress: kind.map(|kind| SavedProgress { kind, length_secs: Some(600), percent, finished }),
        ..rec(id, 10, &[STARRED])
    }
}

#[test]
fn kind_filter_counts_unknown_as_articles() {
    let mut s = store();
    s.upsert_article(&kinded_rec(1, 300, Some(SavedKind::Podcast), 0, false), 0).unwrap();
    s.upsert_article(&kinded_rec(2, 200, Some(SavedKind::Video), 0, false), 0).unwrap();
    s.upsert_article(&kinded_rec(3, 100, None, 0, false), 0).unwrap();
    let count = |kind| s.count_articles(&ArticleQuery { collection: Some(Collection::Starred), kind, ..Default::default() }).unwrap();
    assert_eq!((count(KindFilter::Podcasts), count(KindFilter::Videos), count(KindFilter::Articles), count(KindFilter::All)), (1, 1, 1, 3));
    let q = ArticleQuery { collection: Some(Collection::Starred), kind: KindFilter::Articles, limit: 10, ..Default::default() };
    assert_eq!(s.query_articles(&q).unwrap().items.iter().map(|a| a.id.0).collect::<Vec<_>>(), vec![3]);
}

#[test]
fn most_progress_first_puts_unfinished_first() {
    let mut s = store();
    s.upsert_article(&kinded_rec(1, 400, Some(SavedKind::Article), 30, false), 0).unwrap();
    s.upsert_article(&kinded_rec(2, 300, Some(SavedKind::Article), 80, false), 0).unwrap();
    s.upsert_article(&kinded_rec(3, 200, Some(SavedKind::Article), 100, true), 0).unwrap();
    s.upsert_article(&kinded_rec(4, 100, None, 0, false), 0).unwrap();
    let q = ArticleQuery { collection: Some(Collection::Starred), sort: ArticleSort::Progress, limit: 10, ..Default::default() };
    let ids = |q: &ArticleQuery| s.query_articles(q).unwrap().items.iter().map(|a| a.id.0).collect::<Vec<_>>();
    assert_eq!(ids(&q), vec![2, 1, 4, 3]);
    let q2 = ArticleQuery { limit: 2, ..q.clone() };
    let p1 = s.query_articles(&q2).unwrap();
    let p2 = s.query_articles(&ArticleQuery { after: p1.next.clone(), ..q2 }).unwrap();
    let paged: Vec<u64> = p1.items.iter().chain(p2.items.iter()).map(|a| a.id.0).collect();
    assert_eq!(paged, vec![2, 1, 4, 3]);
}

#[test]
fn least_time_left_first_uses_words_or_play_length() {
    let mut s = store();
    // 2300 words at 30% read: 7 min left. A 52 min podcast at 90%: about 5 min left.
    let mut a = kinded_rec(1, 400, Some(SavedKind::Article), 30, false);
    a.summary_html = format!("<p>{}</p>", "word ".repeat(2300));
    s.upsert_article(&a, 0).unwrap();
    let mut p = kinded_rec(2, 300, Some(SavedKind::Podcast), 90, false);
    p.saved_progress.as_mut().unwrap().length_secs = Some(3120);
    s.upsert_article(&p, 0).unwrap();
    s.upsert_article(&kinded_rec(3, 200, Some(SavedKind::Article), 100, true), 0).unwrap();
    let mut long = kinded_rec(4, 100, None, 0, false);
    long.summary_html = format!("<p>{}</p>", "word ".repeat(9200));
    s.upsert_article(&long, 0).unwrap();
    let q = ArticleQuery { collection: Some(Collection::Starred), sort: ArticleSort::TimeLeft, limit: 10, ..Default::default() };
    let page = s.query_articles(&q).unwrap();
    assert_eq!(page.items.iter().map(|a| a.id.0).collect::<Vec<_>>(), vec![2, 1, 4, 3], "finished last");
    let q2 = ArticleQuery { limit: 1, ..q };
    let mut paged = Vec::new();
    let mut after = None;
    loop {
        let p = s.query_articles(&ArticleQuery { after: after.clone(), ..q2.clone() }).unwrap();
        paged.extend(p.items.iter().map(|a| a.id.0));
        match p.next {
            Some(c) => after = Some(c),
            None => break,
        }
    }
    assert_eq!(paged, vec![2, 1, 4, 3]);
}

#[test]
fn starring_locally_sets_saved_at() {
    let mut s = store();
    s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    s.apply_intent(id(1), &Membership::Starred, true).unwrap();
    assert!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].saved_at > 0);
}

#[test]
fn migration_backfills_saved_at() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        let mut r = starred_rec(1, 10, None, None);
        r.raw_json = r#"{"starred":123}"#.into();
        s.upsert_article(&r, 0).unwrap();
        assert_eq!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].saved_at, 0);
    }
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("DROP TABLE saved_items; DROP TABLE local_progress;").unwrap();
        c.execute_batch(DROP_HIGHLIGHT_STYLES).unwrap();
        c.pragma_update(None, "user_version", 9).unwrap();
    }
    let s = Store::open(&path, "acct").unwrap();
    assert_eq!(saved(&s, ProgressFilter::All, ArticleSort::Saved)[0].saved_at, 123);
}

#[test]
fn migration_drops_like_and_broadcast_rows_and_adds_undo_column() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let mut s = Store::open(&path, "acct").unwrap();
        s.upsert_article(&rec(1, 10, &[]), 0).unwrap();
    }
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO intents(account,article,key,desired,generation,updated) VALUES('acct',1,'like',1,1,0); \
             INSERT INTO remote_state(account,article,key,present,seq) VALUES('acct',1,'broadcast',1,1);",
        )
        .unwrap();
        c.pragma_update(None, "user_version", 11).unwrap();
    }
    let mut s = Store::open(&path, "acct").unwrap();
    assert_eq!(s.pending_count().unwrap(), 0);
    let c = s.conn();
    let n: i64 = c.query_row("SELECT COUNT(*) FROM remote_state WHERE key IN ('like','broadcast')", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    c.execute_batch("SELECT prev_archived FROM undos").unwrap();
    assert!(s.archive(id(1)).is_ok());
}

#[test]
fn a_dev_build_at_version_11_without_highlight_styles_is_repaired() {
    // A development build numbered the Archive migration 0011: its databases are at version 11
    // without the highlight style and colour that 0011 adds on main.
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    drop(Store::open(&path, "acct").unwrap());
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(DROP_HIGHLIGHT_STYLES).unwrap();
        c.pragma_update(None, "user_version", 11).unwrap();
    }
    let s = Store::open(&path, "acct").unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    let c = s.conn();
    c.execute_batch("SELECT style, color FROM highlights; SELECT prev_archived FROM undos").unwrap();
}
