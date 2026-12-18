//! A local-first merge engine: every device is a full replica, and the merged state is a pure function of the set
//! of changes it delivered, whatever their arrival order, batching or transport.
//!
//! The engine is generic over a `Schema` (`schema`), which names an application's entity kinds, text fields and
//! relations and reads the merged state. The engine itself is pure and in memory:
//!
//! - building blocks: `hlc` (hybrid logical clock and stamps), `frac` and `order` (fractional order keys),
//!   `diff3`, `register` (multi-value heads with dots, text versions, tombstones), `derived_id`, `instant`;
//! - the merge: `change` (envelope, body, ops, content id), `causal` (delivered index, causal pasts, forks,
//!   summaries), `state` (applying ops; the state-based join), `text` (version graph, merge base, n-way merge,
//!   ranking), `snapshot`, `replica` (one engine over a `Log`), `gc_page` (checkpoints and pruning in pages);
//! - for tests: `transport` (direct, relay and folder simulations) and `batch` (a from-scratch reference of the
//!   state and of the text partition, sharing no code with the incremental path).
//!
//! `lan` is the plain-HTTP rule a relay and its clients share.

pub mod batch;
pub mod causal;
pub mod change;
pub mod derived_id;
pub mod diff3;
pub mod frac;
pub mod gc_page;
pub mod hlc;
pub mod instant;
pub mod lan;
pub mod order;
pub mod register;
pub mod replica;
pub mod schema;
pub mod snapshot;
pub mod state;
#[cfg(test)]
mod testkit;
pub mod text;
pub mod transport;
