//! Pull paging edges (§13.2): a page token continues strictly after the last change returned, in
//! `(device, dseq, cid)` order; `limit` is clamped to the relay's `pull_changes`; a page holds at most
//! `pull_bytes` of envelopes but always at least one; a change stored mid-pagination with a smaller key comes at the
//! next exchange; a page token whose change was pruned meanwhile still continues.

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::Envelope;
use stow_relay_conformance::*;

fn key(e: &Envelope) -> (stow_todo::hlc::DeviceId, u64, stow_todo::change::Cid) {
    (e.device, e.dseq, e.cid)
}

#[test]
fn a_page_continues_strictly_after_its_token() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let mut all = chain(dev(0xb2), 4);
    all.extend(chain(dev(0xa1), 3));
    a.push_ok(&all);
    all.sort_by_key(key);
    let mut page = Value::Null;
    let mut got: Vec<Envelope> = Vec::new();
    loop {
        let (envs, next) = a.pull_page(&Summary::new(), &page, Some(2));
        assert!(!envs.is_empty(), "no empty page before the end");
        if let Some(last) = got.last() {
            assert!(key(&envs[0]) > key(last), "strictly after the token");
        }
        // The same request again gives the same page (no state on the relay between pages).
        assert_eq!(a.pull_page(&Summary::new(), &page, Some(2)).0, envs);
        got.extend(envs);
        if next.is_null() {
            break;
        }
        page = next;
    }
    assert_eq!(got, all, "every change once, in (device, dseq, cid) order");
}

#[test]
fn an_empty_pull_is_one_empty_page() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (s, v) = a.post("/v1/pull", &json!({ "have": [] }));
    assert_eq!(s, 200);
    assert_eq!((&v["changes"], &v["page"]), (&json!([]), &Value::Null));
    let ca = chain(dev(0xa1), 3);
    a.push_ok(&ca);
    let (envs, page) = a.pull_page(&tip(&ca[2]), &Value::Null, None);
    assert!(envs.is_empty() && page.is_null(), "a caller that holds everything gets nothing");
}

#[test]
fn a_change_stored_mid_pagination_with_a_smaller_key_comes_next_exchange() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let cc = chain(dev(0xc3), 4);
    a.push_ok(&cc);
    let (first, page) = a.pull_page(&Summary::new(), &Value::Null, Some(2));
    assert_eq!(first, cc[..2]);
    // Meanwhile another device's change arrives, with a smaller key than the token.
    let cb = chain(dev(0xb2), 1);
    a.push_ok(&cb);
    let (rest, end) = a.pull_page(&Summary::new(), &page, Some(2));
    assert_eq!(rest, cc[2..], "the continuation is after the token only");
    // A full last page: no token, or one that leads to one empty page.
    if !end.is_null() {
        let (envs, end) = a.pull_page(&Summary::new(), &end, Some(2));
        assert!(envs.is_empty() && end.is_null(), "{end}");
    }
    // The next exchange (a fresh pull) brings it.
    let (again, _) = a.pull_all(&tip(&cc[3]), 1000);
    assert_eq!(again, cb);
}

#[test]
fn limit_is_clamped_to_pull_changes() {
    let Some(r) = Relay::start_with(&[("PULL_CHANGES", "5")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    assert_eq!(a.status()["limits"]["pull_changes"], 5, "status reports the override");
    let ca = chain(dev(0xa1), 12);
    a.push_ok(&ca);
    for limit in [Some(5), Some(6), Some(1000), None] {
        let (envs, page) = a.pull_page(&Summary::new(), &Value::Null, limit);
        assert_eq!(envs.len(), 5, "limit {limit:?}");
        assert!(page.is_string());
    }
    let (envs, _) = a.pull_page(&Summary::new(), &Value::Null, Some(4));
    assert_eq!(envs.len(), 4);
    let (all, pages) = a.pull_all(&Summary::new(), 5);
    assert_eq!((all.len(), pages), (12, 3));
    // Exactly at the end: a full last page either says there is no more, or its token leads to one empty page.
    let (envs, page) = a.pull_page(&tip(&ca[6]), &Value::Null, Some(5));
    assert_eq!(envs.len(), 5);
    if !page.is_null() {
        let (envs, page) = a.pull_page(&tip(&ca[6]), &page, Some(5));
        assert!(envs.is_empty() && page.is_null());
    }
}

#[test]
fn a_page_holds_at_least_one_change_whatever_its_size() {
    let Some(r) = Relay::start_with(&[("PULL_BYTES", "1000")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    let d = dev(0xa1);
    let big1 = opaque(d, 1, None, vec![], &[1u8; 3000]);
    let small = opaque(d, 2, Some(big1.cid), vec![], b"s");
    let big2 = opaque(d, 3, Some(small.cid), vec![], &[2u8; 3000]);
    let tiny: Vec<Envelope> = chain_from(d, 4, Some(big2.cid), 3, "t");
    let all: Vec<Envelope> = [vec![big1.clone(), small.clone(), big2.clone()], tiny.clone()].concat();
    a.push_ok(&all);
    let mut page = Value::Null;
    let mut sizes = Vec::new();
    let mut got = Vec::new();
    loop {
        let (envs, next) = a.pull_page(&Summary::new(), &page, None);
        assert!(!envs.is_empty());
        sizes.push(envs.len());
        got.extend(envs);
        if next.is_null() {
            break;
        }
        page = next;
    }
    assert_eq!(got, all);
    // big1 alone (over the cap), then small (big2 would pass the cap), big2 alone, then the three small ones
    // (each envelope is a few hundred bytes).
    assert_eq!(sizes[..3], [1, 1, 1], "{sizes:?}");
}

#[test]
fn a_page_token_whose_change_was_pruned_still_continues() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 6);
    a.push_ok(&ca);
    let (first, page) = a.pull_page(&Summary::new(), &Value::Null, Some(2));
    assert_eq!(first, ca[..2]);
    // Another device compacts the first three changes away meanwhile.
    let (s, v) = a.put("/v1/snapshots", &snapshot_json(&summary_to_json(&tip(&ca[2])), b"state"));
    assert_eq!(s, 200, "{v}");
    let (s, v) = a.post("/v1/compact", &json!({ "snapshot": v["id"], "upto": summary_to_json(&tip(&ca[2])) }));
    assert_eq!((s, &v["pruned"]), (200, &json!(3)), "{v}");
    let (rest, end) = a.pull_page(&Summary::new(), &page, Some(10));
    assert_eq!(rest, ca[3..], "the pruned change is skipped, the rest continues");
    assert!(end.is_null());
}
