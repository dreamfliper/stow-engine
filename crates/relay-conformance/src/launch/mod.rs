//! The launchers: `rust` (`crates/relay`'s binary) and `cmd` (any command with a JSON handshake).

pub mod cmd;
pub mod rust;

use serde_json::json;

/// A pairing code through the operator API (`POST /v1/admin/pairing-codes`).
pub fn admin_pairing_code(url: &str, admin: &str) -> String {
    let c = crate::Client::new(url, Some(admin));
    let (s, v) = c.post("/v1/admin/pairing-codes", &json!({}));
    assert_eq!(s, 200, "pairing code: {v}");
    v["code"].as_str().expect("code").to_string()
}
