//! The LAN-phase plain-HTTP rule. It lives in `stow_engine::lan` so a sync client applies the same function before
//! it sends a token; re-exported here unchanged.
//!
//! On the relay this is a tripwire for honest clients, **not** an access control: `Host` and
//! `X-Forwarded-Proto` are chosen by the caller, so anyone who can reach the port can pass it. Authentication
//! is the device token; confidentiality on the wire needs TLS. Before the relay is reachable from the internet
//! it must sit behind a TLS-terminating proxy, listen only on the proxy's network, and trust
//! `X-Forwarded-Proto` only from that proxy.

pub use stow_engine::lan::{host_of_authority, plain_http_allowed};
