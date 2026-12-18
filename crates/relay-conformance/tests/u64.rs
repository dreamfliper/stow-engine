//! A dseq is a u64 (`stow-engine`: `as_u64`, any value from 1 up). It appears in envelopes, `have`, `covers`,
//! `upto`, summaries and page tokens, and must come back exact: above 2^53 a double rounds it (2^53 + 1 reads as
//! 2^53), and above 2^63 a signed 64-bit integer wraps. These cases pin what the Rust relay does at 2^53, 2^53 + 1,
//! 2^63 - 1, 2^63 and u64::MAX, and that 2^64 is refused.

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::{Cid, Envelope, base64_encode};
use stow_todo::hlc::{DeviceId, Stamp};
use stow_relay_conformance::*;

const P53: u64 = 1 << 53;
const P63: u64 = 1 << 63;

/// A valid envelope at any dseq (the suite's `opaque` derives the clock from the dseq, which overflows up here).
fn at(device: DeviceId, dseq: u64, prev: Option<Cid>, body: &str) -> Envelope {
    let mut e = Envelope {
        v: 1,
        cid: Cid([0; 16]),
        device,
        dseq,
        prev,
        deps: vec![],
        hlc: Stamp::new(1_794_700_000_000, 0, device).unwrap(),
        enc: "aead-v1+json-v1".into(),
        body: base64_encode(body.as_bytes()),
    };
    e.cid = e.compute_cid();
    e
}

fn after(prev: &Envelope, dseq: u64, body: &str) -> Envelope {
    at(prev.device, dseq, Some(prev.cid), body)
}

/// The raw text of a reply (to see the digits as sent, not as any parser rounds them).
fn raw(r: &Relay, c: &Client, method: &str, path: &str, body: &str) -> (u16, String) {
    let head = format!(
        "{method} {path} HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        c.token.as_deref().unwrap(),
        body.len()
    );
    raw_http(&r.url(), &head, body.as_bytes())
}

#[test]
fn high_dseqs_are_stored_ordered_paged_and_covered_exactly() {
    let mut r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    // Chains behind gaps (their first prev is unknown), so only the order and the paging see the values.
    let b0 = at(dev(0xb2), P53, Some(Cid([9; 16])), "b0");
    let b1 = after(&b0, P53 + 1, "b1");
    let b2 = after(&b1, P53 + 2, "b2");
    let c0 = at(dev(0xc3), P63 - 1, Some(Cid([8; 16])), "c0");
    let c1 = after(&c0, P63, "c1");
    let c2 = at(dev(0xc3), u64::MAX - 1, Some(Cid([7; 16])), "c2");
    let c3 = after(&c2, u64::MAX, "c3");
    let all = vec![b0.clone(), b1.clone(), b2.clone(), c0.clone(), c1.clone(), c2.clone(), c3.clone()];
    let mut shuffled = all.clone();
    shuffled.reverse();
    shuffled.swap(1, 4);
    assert_eq!(a.push_ok(&shuffled), ["stored"; 7]);
    assert_eq!(a.push_ok(&all), ["duplicate"; 7], "each is known by its cid");
    assert!(a.summary().is_empty(), "every chain has a gap");

    // In (device, dseq) order as u64: 2^53 before 2^53 + 1, 2^63 - 1 before 2^63 before u64::MAX - 1.
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, all);
    // The order survives a restart, a kill and an eviction (a relay that keeps a u64 in a signed column must read it
    // back as one; an evicted object rebuilds nothing from memory).
    if target().caps().contains(&Cap::Restart) {
        r.restart(false);
        assert_eq!(a.pull_all(&Summary::new(), 1000).0, all, "after a restart");
    }
    if target().caps().contains(&Cap::KillRestart) {
        r.restart(true);
        assert_eq!(a.pull_all(&Summary::new(), 1000).0, all, "after a kill and a start");
    }
    if target().caps().contains(&Cap::Evict) {
        r.inst.evict();
        assert_eq!(a.pull_all(&Summary::new(), 1000).0, all, "after an eviction");
    }
    // One per page: every token continues strictly after its change.
    let (paged, pages) = a.pull_all(&Summary::new(), 1);
    assert_eq!(paged, all);
    assert!(pages == 7 || pages == 8, "{pages}");
    // The digits on the wire.
    let (s, text) = raw(&r, &a, "POST", "/v1/pull", r#"{"have":[]}"#);
    assert_eq!(s, 200, "{text}");
    for n in [P53 + 1, P63, u64::MAX] {
        assert!(text.contains(&format!("\"dseq\":{n}")), "{n} exactly: {text}");
    }

    // Coverage walks prev from the held tip: holding b1 covers b0 and b1.
    let have = summary_to_json(&tip(&b1));
    let (s, v) = a.post("/v1/pull", &json!({ "have": have }));
    assert_eq!(s, 200, "{v}");
    let got: Vec<Envelope> = v["changes"].as_array().unwrap().iter().map(|e| Envelope::from_json(e).unwrap()).collect();
    assert_eq!(got, all[2..]);
    // A tip at u64::MAX is a valid tip; one past it is not a u64.
    let mut max_tip = Summary::new();
    max_tip.entry(dev(0xc3)).or_default().insert((u64::MAX, c3.cid));
    assert_eq!(a.pull_all(&max_tip, 1000).0, all[..5]);
    let over = format!(r#"{{"have":[["00000000000000c3",18446744073709551616,"{}"]]}}"#, c3.cid);
    let (s, text) = raw(&r, &a, "POST", "/v1/pull", &over);
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    assert_error(s, &v, 400, "BAD_REQUEST");
    let page = format!("00000000000000c3:18446744073709551616:{}", c3.cid);
    let (s, v) = a.post("/v1/pull", &json!({ "have": [], "page": page }));
    assert_error(s, &v, 400, "BAD_REQUEST");
    // A page token at u64::MAX is the end.
    let (s, v) = a.post("/v1/pull", &json!({ "have": [], "page": format!("00000000000000c3:{}:{}", u64::MAX, c3.cid) }));
    assert_eq!((s, &v["changes"], &v["page"]), (200, &json!([]), &Value::Null), "{v}");

    // An envelope at 2^64 is not one.
    let line = c3.to_json().to_string().replace(&u64::MAX.to_string(), "18446744073709551616");
    let (s, v) = a.post_raw("/v1/push", format!(r#"{{"changes":[{line}]}}"#));
    assert_eq!(s, 200, "{v}");
    assert_eq!((&v["results"][0]["status"], &v["results"][0]["error"]), (&json!("rejected"), &json!("BAD_ENVELOPE")), "{v}");
}

#[test]
fn summary_tips_above_2_53_are_exact() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    // The relay never checks that prev is the same device at dseq - 1, so a chain from 1 can jump high and be
    // advertised.
    let a1 = at(dev(0xa1), 1, None, "a1");
    let a2 = after(&a1, P53 + 1, "a2");
    let d1 = at(dev(0xd4), 1, None, "d1");
    let d2 = after(&d1, P63, "d2");
    let d3 = after(&d2, u64::MAX, "d3");
    assert_eq!(a.push_ok(&[a2.clone(), a1.clone(), d3.clone(), d2.clone(), d1.clone()]), ["stored"; 5]);
    let mut want = Summary::new();
    want.entry(dev(0xa1)).or_default().insert((P53 + 1, a2.cid));
    want.entry(dev(0xd4)).or_default().insert((u64::MAX, d3.cid));
    assert_eq!(a.summary(), want);
    let (s, text) = raw(&r, &a, "GET", "/v1/summary", "");
    assert_eq!(s, 200, "{text}");
    assert!(text.contains(&format!("{},", P53 + 1)) && text.contains(&format!("{},", u64::MAX)), "{text}");
    assert_eq!(a.pull_all(&tip(&a2), 1000).0, [d1.clone(), d2.clone(), d3.clone()]);
    assert_eq!(a.pull_all(&want, 1000).0, Vec::<Envelope>::new());
}
