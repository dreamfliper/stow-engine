# stow-relay

The optional store-and-forward sync peer of `docs/spec.md` §13. It stores every well-formed change it is given and
returns what a caller's summary lacks. It never decodes a body, never orders and never merges. Envelope validation,
`cid` and summaries come from `stow-engine` (`crates/engine`); the tests run `stow-todo` replicas against it.

axum 0.8, rusqlite 0.43 (bundled SQLite, WAL), tokio 1.54. A member of this repository's Cargo workspace.

## Build, test, run

From the repository root:

```sh
cargo test -p stow-relay         # unit + tests/relay.rs (HTTP) + tests/convergence.rs (replicas through HTTP)
                                 # + tests/compaction.rs (POST /v1/compact, schema-1 migration)
                                 # the black-box suite over a URL is crates/relay-conformance
cargo build --release -p stow-relay
STOW_RELAY_DATA_DIR=./data ./target/release/stow-relay serve     # 127.0.0.1:8787 by default
STOW_RELAY_DATA_DIR=./data ./target/release/stow-relay pair      # one-time pairing code (10 min)
```

Storage is SQLite schema 2 (compaction added `pruned_changes`); a schema-1 database is migrated in place when the
relay opens it. `POST /v1/compact` (`docs/spec.md` §13.2) lets a device drop the envelopes of stable changes a
snapshot covers; the relay keeps their headers, so summaries and pulls stay exact.

Subcommands: `serve` (default), `pair`, `backup`, `healthcheck`. Environment variables are listed in
`src/config.rs`. SIGTERM / SIGINT shut down gracefully.

## Test-only limit overrides

The conformance suite (`crates/relay-conformance`) shrinks limits from outside the process. These variables are read only
when `STOW_RELAY_TEST_LIMITS=1` is set **and** `STOW_RELAY_LISTEN` is a loopback address. Any `STOW_RELAY_TEST_*`
variable without the gate, the gate on a non-loopback address (the container's `0.0.0.0`, a LAN address), a gate
value other than `1`, an unknown `STOW_RELAY_TEST_*` name or a value out of range stops the relay at start with an
error, so a stray variable cannot weaken a deployed relay. Each override in effect is logged as a warning at start,
and `GET /v1/status` reports the limits in effect.

| Variable | Overrides (`Limits` in `src/config.rs`) | Default |
|---|---|---|
| `STOW_RELAY_TEST_RATE_PER_SEC`, `STOW_RELAY_TEST_RATE_BURST` | requests per second per token, and the bucket size (≥ 0, ≥ 1) | 20, 50 |
| `STOW_RELAY_TEST_PAIRING_PER_SEC`, `STOW_RELAY_TEST_PAIRING_BURST` | pairing attempts, all callers together (≥ 0, ≥ 1) | 1, 10 |
| `STOW_RELAY_TEST_PAIRING_TTL_MS` | pairing code lifetime | 600000 |
| `STOW_RELAY_TEST_WS_PING_MS`, `STOW_RELAY_TEST_WS_IDLE_MS` | WebSocket ping period and idle close | 30000, 90000 |
| `STOW_RELAY_TEST_PULL_CHANGES`, `STOW_RELAY_TEST_PULL_BYTES` | changes and envelope bytes per pull page | 1000, 8 MiB |
| `STOW_RELAY_TEST_PUSH_CHANGES`, `STOW_RELAY_TEST_PUSH_BYTES` | changes and request bytes per push | 200, 4 MiB |
| `STOW_RELAY_TEST_SNAPSHOT_BYTES` | snapshot `body` bytes | 64 MiB |
| `STOW_RELAY_TEST_QUOTA_BYTES` | the soft quota behind `quota_warning` (≥ 0) | 1 GiB |

Times are milliseconds (≥ 1), sizes bytes, counts ≥ 1 unless noted. Another relay that wants to pass the suite's
`limits` cases honours the same names.

## Auth

- A device pairs with a one-time code: `POST /v1/devices {pairing_code, device_id, name, client_version}` returns
  a 32-byte base64url bearer token. The relay stores only its SHA-256.
- Every other `/v1/*` request carries `Authorization: Bearer <device token>`. `/healthz` and `GET /v1/status`
  without a token answer with `server_time` only.
- `/v1/admin/*` (create pairing codes, list and revoke tokens) takes the admin token from
  `STOW_RELAY_ADMIN_TOKEN_FILE` (default `<data>/admin-token`, created at first start).
- Any device token may push any device's changes (forwarding). Revoking a token cuts relay access only; removing
  a device from the data is the `retire` op.
- The plain-HTTP LAN rule (`src/lan.rs`) trusts the caller's `Host` and `X-Forwarded-Proto`: it stops honest
  clients from using plain HTTP over the internet, it does not stop an attacker. Tokens and data cross the LAN
  in clear. Before the relay is reachable from the internet it must sit behind a TLS-terminating proxy, listen
  only on that proxy's network, and trust `X-Forwarded-Proto` only from that proxy.

## Container

`Dockerfile` builds an image (distroless runtime, uid 65532, no shell). The build context is the repository
root:

```sh
docker build -f crates/relay/Dockerfile -t stow-relay .
docker run -p 18733:18733 -v stow-relay-data:/data stow-relay
```

The image listens on `0.0.0.0:18733` with `STOW_RELAY_PLAIN_HTTP=lan`, keeps its data in the `/data` volume (a
bind-mounted directory must be writable by uid 65532), and checks itself with `stow-relay healthcheck`. A pairing
code comes from `stow-relay pair` run against the same data directory, or from `POST /v1/admin/pairing-codes` with
the admin token in `/data/admin-token`.
