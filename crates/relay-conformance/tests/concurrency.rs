//! Concurrent requests: pushes of the same changes through several tokens at once store each change exactly once;
//! pulls running beside pushes see consistent pages and miss nothing in the end.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use serde_json::Value;
use stow_todo::causal::Summary;
use stow_relay_conformance::*;

#[test]
fn concurrent_pushes_of_one_cid_store_it_once() {
    let r = Relay::start();
    let clients: Vec<Client> = (0..6).map(|i| r.pair(&format!("00000000000000{:02x}", 0xa0 + i), &format!("D{i}")).0).collect();
    let ca = chain(dev(0xf1), 30);
    for round in 0..3 {
        let barrier = Arc::new(Barrier::new(clients.len()));
        let results: Vec<Vec<(String, String)>> = std::thread::scope(|s| {
            let handles: Vec<_> = clients
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let barrier = barrier.clone();
                    // Each pusher sends the round's ten changes, rotated, so batches overlap differently.
                    let mut mine: Vec<_> = ca[round * 10..round * 10 + 10].to_vec();
                    mine.rotate_left(i % 10);
                    s.spawn(move || {
                        barrier.wait();
                        let (st, v) = c.push(&mine);
                        assert_eq!(st, 200, "{v}");
                        v["results"].as_array().unwrap().iter().map(|x| (x["cid"].as_str().unwrap().to_string(), x["status"].as_str().unwrap().to_string())).collect()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut stored: BTreeMap<String, usize> = BTreeMap::new();
        for (cid, status) in results.into_iter().flatten() {
            assert!(status == "stored" || status == "duplicate", "{status}");
            *stored.entry(cid).or_default() += usize::from(status == "stored");
        }
        assert_eq!(stored.len(), 10);
        assert!(stored.values().all(|n| *n == 1), "every change stored exactly once: {stored:?}");
    }
    assert_eq!(clients[0].summary(), tip(&ca[29]));
    assert_eq!(clients[0].pull_all(&Summary::new(), 1000).0, ca, "each change once");
}

#[test]
fn pulls_beside_pushes_see_consistent_pages() {
    let r = Relay::start();
    let (pusher, _) = r.pair("00000000000000a1", "A");
    let (puller, _) = r.pair("00000000000000b2", "B");
    let ca = chain(dev(0xa1), 300);
    let start = Barrier::new(2);
    let done = AtomicBool::new(false);
    let lens = std::thread::scope(|s| {
        s.spawn(|| {
            start.wait();
            for part in ca.chunks(10) {
                pusher.push_ok(part);
            }
            done.store(true, Ordering::SeqCst);
        });
        let pulls = s.spawn(|| {
            start.wait();
            let mut lens = Vec::new();
            // Pull until the pusher is done, then once more (bounded, should the pusher fail).
            loop {
                let last = done.load(Ordering::SeqCst);
                let mut page = Value::Null;
                let mut seen = Vec::new();
                loop {
                    let (envs, next) = puller.pull_page(&Summary::new(), &page, Some(25));
                    seen.extend(envs.into_iter().map(|e| e.dseq));
                    if next.is_null() {
                        break;
                    }
                    page = next;
                }
                let mut sorted = seen.clone();
                sorted.sort();
                sorted.dedup();
                assert_eq!(sorted, seen, "pages are ordered and never repeat");
                // Batches are stored whole: what one pull sees is a prefix of the chain.
                assert_eq!(seen, (1..=seen.len() as u64).collect::<Vec<_>>());
                lens.push(seen.len());
                if last || lens.len() >= 5000 {
                    return lens;
                }
            }
        });
        pulls.join().unwrap()
    });
    // The pulls really ran beside the pushes: at least one saw part of the chain.
    assert!(lens.iter().any(|n| (1..300).contains(n)), "no pull overlapped the pushes: {lens:?}");
    assert_eq!(puller.pull_all(&Summary::new(), 1000).0, ca);
}
