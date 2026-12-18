//! `GET /v1/ws` (§13.2): notification only. A poke goes to every other token of the space after something was
//! stored (a push with at least one new change, a new snapshot), never to the pusher, never for duplicates. A
//! socket closes on revocation and when its token opens a newer one; a client message over 64 KiB closes it. The
//! client's text `ping` gets the text `pong` (the heartbeat both relays answer). Server pings and the idle close are
//! `Cap::WsServerIdle`.

use std::time::Duration;

use serde_json::json;
use stow_relay_conformance::*;

const QUIET: Duration = Duration::from_millis(400);
const WAIT: Duration = Duration::from_secs(5);

/// A socket that is open and registered: the relay answers it a poke after a push of the other client.
fn settled(ws: &mut Ws) {
    // Nothing to do but give the upgrade a moment to finish on the relay side.
    assert_eq!(ws_next(ws, Duration::from_millis(150)), WsEvent::Quiet);
}

#[test]
fn pokes_go_to_every_other_token_and_never_for_duplicates() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let (c, _) = r.pair("00000000000000c3", "C");
    let mut wa = ws_connect(&r.url(), a.token.as_deref().unwrap());
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    let mut wc = ws_connect(&r.url(), c.token.as_deref().unwrap());
    for w in [&mut wa, &mut wb, &mut wc] {
        settled(w);
    }
    let ca = chain(dev(0xa1), 3);
    a.push_ok(&ca[..1]);
    assert_eq!(ws_next(&mut wb, WAIT), WsEvent::Poke, "B is poked after A's push");
    assert_eq!(ws_next(&mut wc, WAIT), WsEvent::Poke, "C too (fan-out)");
    assert_eq!(ws_next(&mut wa, QUIET), WsEvent::Quiet, "A is not poked by its own push");

    // A duplicate push stores nothing and pokes nobody; then a push with one new and one duplicate change pokes once.
    a.push_ok(&ca[..1]);
    b.push_ok(&ca[..1]);
    a.push_ok(&ca[..2]);
    assert_eq!(ws_next(&mut wb, WAIT), WsEvent::Poke);
    assert_eq!(ws_next(&mut wb, QUIET), WsEvent::Quiet, "exactly one poke: the duplicates poked nobody");
    assert_eq!(ws_next(&mut wc, WAIT), WsEvent::Poke);
    assert_eq!(ws_next(&mut wc, QUIET), WsEvent::Quiet);
    assert_eq!(ws_next(&mut wa, QUIET), WsEvent::Quiet, "B's duplicate push did not poke A");

    // A rejected change stores nothing and pokes nobody.
    let mut bad = ca[2].to_json();
    bad["cid"] = json!("00000000000000000000000000000000");
    assert_eq!(a.post("/v1/push", &json!({ "changes": [bad] })).0, 200);
    assert_eq!(ws_next(&mut wb, QUIET), WsEvent::Quiet);
}

#[test]
fn a_new_snapshot_pokes_and_a_duplicate_does_not() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let mut wa = ws_connect(&r.url(), a.token.as_deref().unwrap());
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    settled(&mut wa);
    settled(&mut wb);
    let snap = snapshot_json(&json!([]), b"state");
    assert_eq!(a.put("/v1/snapshots", &snap).1["status"], "stored");
    assert_eq!(ws_next(&mut wb, WAIT), WsEvent::Poke);
    assert_eq!(ws_next(&mut wa, QUIET), WsEvent::Quiet);
    assert_eq!(a.put("/v1/snapshots", &snap).1["status"], "duplicate");
    assert_eq!(ws_next(&mut wb, QUIET), WsEvent::Quiet, "a duplicate snapshot pokes nobody");
}

#[test]
fn the_upgrade_needs_a_live_token() {
    let r = Relay::start();
    let (a, a_id) = r.pair("00000000000000a1", "A");
    assert_eq!(ws_try(&r.url(), None).err(), Some(401));
    assert_eq!(ws_try(&r.url(), Some("not-a-real-token-not-a-real-token-xx")).err(), Some(401));
    assert_eq!(a.delete(&format!("/v1/devices/{a_id}")).0, 200);
    assert_eq!(ws_try(&r.url(), a.token.as_deref()).err(), Some(401), "a revoked token");
}

/// The other tokens' sockets stay open and are still poked: only the revoked token's socket closes.
fn others_stay_open(r: &Relay, wa: &mut Ws) {
    let (c, _) = r.pair("00000000000000c3", "C");
    c.push_ok(&chain(dev(0xc3), 1));
    assert_eq!(ws_next(wa, WAIT), WsEvent::Poke, "another token's socket stays open after a revocation");
}

#[test]
fn revocation_closes_the_socket() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let mut wa = ws_connect(&r.url(), a.token.as_deref().unwrap());
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    settled(&mut wa);
    settled(&mut wb);
    assert_eq!(b.delete(&format!("/v1/devices/{b_id}")).0, 200);
    assert!(ws_closes(&mut wb, WAIT), "the revoked token's socket is closed");
    others_stay_open(&r, &mut wa);
}

#[test]
fn operator_revocation_closes_the_socket() {
    if !need(Cap::Admin) {
        return;
    }
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let mut wa = ws_connect(&r.url(), a.token.as_deref().unwrap());
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    settled(&mut wa);
    settled(&mut wb);
    assert_eq!(r.admin().delete(&format!("/v1/admin/devices/{b_id}")).0, 200);
    assert!(ws_closes(&mut wb, WAIT));
    others_stay_open(&r, &mut wa);
}

#[test]
fn one_socket_per_token() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (c, _) = r.pair("00000000000000c3", "C");
    let ct = c.token.clone().unwrap();
    let mut w1 = ws_connect(&r.url(), &ct);
    settled(&mut w1);
    let mut w2 = ws_connect(&r.url(), &ct);
    assert!(ws_closes(&mut w1, WAIT), "the older socket of a token closes");
    settled(&mut w2);
    a.push_ok(&chain(dev(0xa1), 1));
    assert_eq!(ws_next(&mut w2, WAIT), WsEvent::Poke, "the newer one stays and is poked");
}

#[test]
fn an_oversized_client_message_closes_the_socket() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let mut w = ws_connect(&r.url(), a.token.as_deref().unwrap());
    settled(&mut w);
    // Small messages and one of exactly 64 KiB keep the socket open: it is still poked afterwards.
    w.send(tungstenite::Message::Text("ping".into())).expect("send a small text message");
    w.send(tungstenite::Message::Binary(vec![0u8; 64 << 10].into())).expect("send 64 KiB");
    w.send(tungstenite::Message::Text("x".repeat(64 << 10).into())).expect("send 64 KiB of text");
    assert_eq!(ws_next(&mut w, QUIET), WsEvent::Quiet, "messages up to 64 KiB do not close the socket");
    b.push_ok(&chain(dev(0xb2), 1));
    assert_eq!(ws_next(&mut w, WAIT), WsEvent::Poke, "the socket stayed open");
    let _ = w.send(tungstenite::Message::Binary(vec![0u8; (64 << 10) + 1].into()));
    assert!(ws_closes(&mut w, WAIT), "a message over 64 KiB closes the socket");
}

#[test]
fn a_text_ping_gets_a_text_pong() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let mut w = ws_connect(&r.url(), a.token.as_deref().unwrap());
    settled(&mut w);
    for i in 0..3 {
        w.send(tungstenite::Message::Text("ping".into())).expect("send ping");
        assert!(ws_pong(&mut w, WAIT), "ping {i} is answered with the text pong");
    }
    // Only the exact text is a ping: anything else gets no answer, and the socket stays open.
    w.send(tungstenite::Message::Text("PING".into())).expect("send PING");
    assert!(!ws_pong(&mut w, QUIET), "only the text ping is answered");
    b.push_ok(&chain(dev(0xb2), 1));
    assert_eq!(ws_next(&mut w, WAIT), WsEvent::Poke, "the socket stayed open");
}

#[test]
fn pings_keep_an_answering_client_and_silence_closes() {
    if !need(Cap::WsServerIdle) {
        return;
    }
    let Some(r) = Relay::start_with(&[("WS_PING_MS", "200"), ("WS_IDLE_MS", "900")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let st = a.status();
    assert_eq!((st["limits"]["ws_ping_secs"].as_f64(), st["limits"]["ws_idle_secs"].as_f64()), (Some(0.2), Some(0.9)), "{st}");
    let mut wa = ws_connect(&r.url(), a.token.as_deref().unwrap());
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    // B keeps reading (tungstenite answers each ping) for twice the idle limit and stays open.
    assert_eq!(ws_next(&mut wb, Duration::from_millis(1800)), WsEvent::Quiet, "an answering client stays connected");
    // A read nothing all that time: it sent no pong, so the relay closed it.
    assert!(ws_closes(&mut wa, WAIT), "a silent client is closed after the idle limit");
}

#[test]
fn an_evicted_relay_still_pokes() {
    if !need(Cap::Evict) {
        return;
    }
    let mut r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let mut wb = ws_connect(&r.url(), b.token.as_deref().unwrap());
    settled(&mut wb);
    r.inst.evict();
    a.push_ok(&chain(dev(0xa1), 1));
    assert_eq!(ws_next(&mut wb, WAIT), WsEvent::Poke, "a socket survives eviction and is poked");
}
