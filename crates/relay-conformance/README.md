# relay-conformance

The black-box suite for Stow sync relays (`docs/spec.md` §13). Every test talks to a relay over its base URL;
nothing reads a relay's files, database or config, so another relay (for example one on Cloudflare Durable
Objects, not in this repository) can show it behaves like `crates/relay`. It depends on `stow-engine` and
`stow-todo` (envelopes, cids, replicas) and never on `stow-relay`.

`crates/relay/tests` keeps the white-box cases: the WAL mode, backups and file modes, the schema-1 migration, the
LAN rule with a forged `Host`, and a relay restored from an older backup file.

## Run

```sh
cargo test -p stow-relay-conformance    # against crates/relay (built first, into crates/relay/target)
```

Every relay listens on 127.0.0.1 on a free port with a fresh temporary store, and is stopped when its test ends.
If the test process dies without stopping it (Ctrl-C, a CI timeout, SIGKILL), a watchdog per relay (`sh` blocked
on a pipe only the test process holds) KILLs the relay's process group when that pipe closes; the temporary
directories of dead test processes (`$TMPDIR/stow-conformance-<pid>-…`) are removed by the next run.

## Targets

`STOW_CONFORMANCE_TARGET` picks the launcher.

- **`rust`** (default): `crates/relay/target/debug/stow-relay serve`, built by the suite with `cargo build` of
  `crates/relay` (`STOW_RELAY_BIN` names another binary and skips the build). The environment is cleared; the launcher writes its
  own admin token file, turns backups off, and passes limits as `STOW_RELAY_TEST_*`. Pairing codes come from
  `POST /v1/admin/pairing-codes`.
- **`cmd`**: any relay. `STOW_CONFORMANCE_CMD` is run with `sh -c` in its own process group, with
  `STOW_CONFORMANCE_DATA_DIR` (an empty temporary directory) and `STOW_CONFORMANCE_PORT` (a free loopback port),
  both the same across that instance's restarts, and the `STOW_RELAY_TEST_*` limits when the target declares
  `limits`. The caller's other variables are passed on, except every `STOW_RELAY_*` but `STOW_RELAY_BIN`, so a
  stray override in the shell cannot change the relay under test. Its first stdout line, once it serves, is the
  handshake:

  ```json
  {"url": "http://127.0.0.1:8787", "admin_token": "…", "pairing_command": "…", "evict_command": "…", "login_command": "…"}
  ```

  `url` is required, and one of `admin_token` (pairing codes through the operator API) or `pairing_command`
  (`sh -c`, its trimmed stdout is a code). `evict_command` backs `evict`. `login_command` backs `login`: with
  `STOW_CONFORMANCE_LOGIN_IDENTITY` (a test identity's name; its address is `<name>@example.com`) and
  `STOW_CONFORMANCE_LOGIN_PURPOSE` (`login` or `manage`) it runs a whole browser sign-in against the launcher's fake
  Google and prints one JSON object, the fields of the app's callback (`code` and `email`, or `error`) and the PKCE
  `verifier`. The launcher's allowlist must admit alice, bob, carol, dave, erin and unverified, and nobody else (the
  tests sign in as mallory to be refused). Every command gets `STOW_CONFORMANCE_URL` and `STOW_CONFORMANCE_DATA_DIR`. `STOW_CONFORMANCE_CAPS` lists the capabilities (comma-separated). A restart
  stops the group (TERM; KILL for a hard restart) and runs the command again; the URL must not change.
  `STOW_CONFORMANCE_START_SECS` (default 60) bounds the wait for the handshake. `scripts/rust-relay.sh` wraps the
  Rust relay this way; it is how the `cmd` launcher itself is checked (run in `crates/relay-conformance`):

  ```sh
  STOW_CONFORMANCE_TARGET=cmd STOW_CONFORMANCE_CMD="$PWD/scripts/rust-relay.sh" \
  STOW_CONFORMANCE_CAPS=restart,kill_restart,limits,admin,ws_server_idle \
  STOW_RELAY_BIN="$PWD/../relay/target/debug/stow-relay" cargo test
  ```

## Capabilities

| Capability | Meaning | `rust` |
|---|---|---|
| `restart` | clean stop and start on the same state and URL | yes |
| `kill_restart` | kill without shutdown, start on the same state and URL | yes |
| `limits` | honours the `STOW_RELAY_TEST_*` overrides (`crates/relay/README.md`) | yes |
| `admin` | operator API: `GET /v1/admin/devices`, `DELETE /v1/admin/devices/{id}` | yes |
| `ws_server_idle` | WebSocket pings sent by the relay and the idle close; `limits.ws_ping_secs` and `ws_idle_secs` in the status | yes |
| `evict` | drop in-memory state, keep stored state (a Durable Object eviction) | no |
| `json_errors_everywhere` | the JSON error envelope for a wrong method and a non-integer path id too | no (see below) |
| `login` | sign-in (only the Durable Objects relay has it): the launcher yields login codes for test identities through a fake Google | no: the sign-in routes are 404 there |

A test that needs a capability the target lacks returns early and says so on stderr, past libtest's output
capture, as `CONFORMANCE SKIP <test> on target <name>: lacks capability <cap>`. Each test binary first prints `CONFORMANCE target <name> lacks: …`. Every
relay of the suite gets rates of 100,000 per second unless a test sets its own, so a target without `limits`
may see 429s that are not failures of the case under test.

## A client's tests on the same relay

A client's own end-to-end tests can read the same three variables (`STOW_CONFORMANCE_TARGET=cmd`,
`STOW_CONFORMANCE_CMD`, `STOW_CONFORMANCE_CAPS`) and start a relay the way the `cmd` launcher does, to run against
another relay instead of the Rust one.

## Files

| File | Tests | What |
|---|---|---|
| `tests/http.rs` | 17 | health, status, auth everywhere, opaque tokens, push / summary / pull, forks, per-change rejection, 400s, default size limits (4 MiB exactly, a 3 MiB client batch), devices and revocation (a token revokes only itself: 403 `NOT_THIS_DEVICE` for any other id), operator API, state hashes, the error envelope everywhere |
| `tests/pairing.rs` | 4 | one-time codes typed loosely, request checks, expiry, the pairing rate limit shared by every caller of the space |
| `tests/paging.rs` | 6 | strictly after the token, an empty pull, a smaller key stored mid-pagination, the `limit` clamp, at least one change per page, a token whose change was pruned |
| `tests/limits.rs` | 6 | push count and bytes, the 413 after reading the body, a declared length far over, snapshot size, rate per token, the soft quota |
| `tests/snapshots.rs` | 4 | store, dedupe, list and fetch fields, validation, anchors without headers, a 6 MiB round trip |
| `tests/compaction.rs` | 5 | the ported replica scenario, a partial `upto`, idempotence, `supersedes`, request checks |
| `tests/ws.rs` | 10 | pokes to every other token, none for duplicates or rejections, snapshot pokes, the upgrade's auth, revocation (only that token's socket), one socket per token, the 64 KiB message limit (64 KiB stays open, one byte more closes), the text `ping` answered with the text `pong`, server pings and idle close, eviction |
| `tests/restart.rs` | 3 | everything stored survives a clean restart, a kill and an eviction |
| `tests/convergence.rs` | 2 | replicas converge through the relay (ported), a fork and rotation |
| `tests/concurrency.rs` | 2 | the same changes pushed through six tokens at once are stored once; pulls beside pushes |
| `tests/u64.rs` | 2 | a dseq at 2^53, 2^53 + 1, 2^63 - 1, 2^63 and u64::MAX stored, ordered, paged, covered and advertised exactly, also after a restart, a kill and an eviction; 2^64 refused in an envelope, a `have` and a page token |
| `tests/login.rs` | 7 | sign-in: a login's token and its new space, a second device of the account in the same space and another person in another, forged, replayed and mismatched codes, closed sign-up, plain revoke self-only and the gated remove with its membership check, account deletion then 401 for every device; on a target without `login`, every sign-in route is 404 |
| `tests/differential.rs` | 1 | one scripted sequence, normalised, equal on two fresh relays and to `tests/golden/differential.json` |

The golden transcript was recorded from the Rust relay; `STOW_CONFORMANCE_BLESS=1 cargo test --test differential`
rewrites it (only on the `rust` target).

## Contract or incidental

A value is contract when the shipped client depends on it or the spec states it as behaviour; otherwise it is one
relay's choice and no test asserts it. The differential test masks the incidental values.

| Value | Decision | Why |
|---|---|---|
| `account_id` (1 on the Rust relay) | incidental, may be left out | the client reads it with a default of 0 and only shows it; a space-scoped relay has no meaningful number; the differential drops the key |
| device token: 43 characters, base64url of 32 bytes | incidental | contract is an opaque string of 1-256 characters (the relay's `Bearer` parser caps 256), sent back as `Authorization: Bearer <token>`; device tokens will carry a space prefix (`<space>.<secret>`) |
| `token_id` is a JSON integer | contract | the client parses it with `as_i64`, stores it in the token file and sends it in `DELETE /v1/devices/{token id}` |
| `token_id` values (SQLite rowids, shared across the relay) | incidental | only identity and distinctness are asserted |
| snapshot `id` is a JSON integer | contract | the client parses it with `as_i64` and sends it in `compact` |
| snapshot `id` values | incidental | only identity is asserted |
| page token: a string, or null at the end | contract | the client passes it back untouched |
| page token format `<device>:<dseq>:<cid>` | incidental | opaque; a foreign or forged token is not tested beyond "garbage is 400" |
| a full last page with a token that leads to one empty page | incidental | either is accepted |
| `relay_id`: a non-empty string, stable across restarts | contract | shown and stored by the client |
| `relay_id` length 16 hex | incidental | |
| pairing code length 8 and its alphabet | incidental | codes come from the launcher; the whole code, any routing prefix included (a space-scoped relay's `<space>.<code>`), is matched ignoring case, spaces and dashes (§13.3, typed by hand), which is contract; a space id inside a code must survive that (lowercase hex or Crockford base32, say) |
| pairing rate limit | contract: one bucket for every caller of a space | the caller has no token yet; one relay-wide bucket (the Rust relay) passes too; the test retries a spent code the relay can route |
| `server_time`, `created_at`, `last_seen_at`, `revoked_at` format `YYYY-MM-DDTHH:MM:SS.mmmZ` | contract | the client reads `server_time` for its clock check (§17) |
| `last_seen_at` granularity (written at most once a minute) | incidental | set after use is contract |
| error `code` and the envelope `{error: {code, message}, server_time}` | contract | |
| error `message` text | incidental | |
| poke frame `{"type":"poke"}`, the only server message but the `pong` below | contract | the client matches `"poke"` |
| the text `ping` from a client is answered with the text `pong` | contract | the heartbeat both relays answer (a Durable Object cannot send protocol pings); the client sends one every 30 s, ignores `pong`, and reconnects after 75 s in which nothing arrived |
| no poke after a compaction | incidental | not asserted; §13.2 leaves it open |
| `usage_bytes`: an integer that grows with stored changes and not with duplicates | contract | the client compares it with its own file size to decide on a compaction |
| `usage_bytes` value | incidental | each relay's own storage accounting |
| `pruned_bytes` | contract: present, an integer, 0 when nothing was pruned and positive otherwise | the client's `compact` fails without it; only its exact value is incidental |
| `pruned`, `snapshots_dropped` | contract | the client's `compact` reads them and fails without them |
| `stored`, `known` | contract | §13.2 lists them in the compact reply; the client does not read them |
| default `quota_bytes` value (1 GiB on the Rust relay, §13.4) | incidental | a Durable Object holds at most 1 GB on Free; the soft-warning behaviour is asserted through the `QUOTA_BYTES` override, the differential masks the value |
| `limits.ws_ping_secs`, `limits.ws_idle_secs` | capability `ws_server_idle` | a relay that does not ping leaves them out; the client never reads them |
| snapshot `size` = length of the `body` string | contract | the client reads `size` |
| pull order `(device, dseq, cid)` | contract | §13.2; a change stored mid-pagination with a smaller key comes next exchange |
| default limits: 200 changes and 4 MiB per push, 1000 changes and 8 MiB per pull page, 1 MiB body, 64 deps | contract | §13.2, §14; asserted at their defaults, in `status` and by requests (a 4 MiB body accepted, one byte more refused) |
| 64 MiB snapshot body | contract by spec, not asserted at its default | the suite checks the limit through `SNAPSHOT_BYTES` and round-trips 6 MiB |
| rate 20/s burst 50, pairing 1/s burst 10, pairing TTL 10 minutes, ping 30 s, idle 90 s | incidental values | the behaviour is asserted through overrides |
| the drain window (8 MiB over the limit read before the 413) | incidental | a 413 delivered as a reply after a few MiB over is contract |
| WebSocket client message limit 64 KiB | contract | §13.2 |
| anonymous `GET /v1/status` is `{server_time}` only | contract | the health check of §13.2 |
| operator API under `/v1/admin/*` | capability `admin` | a space-scoped relay has no global bootstrap token |
| snapshot dedupe on the `covers` text, not on the set of tips | incidental | not asserted (the Rust relay stores a second snapshot when the same tips come in another order; both anchor the same tips) |

## Known deviations of the Rust relay

`tests/http.rs` `every_error_is_the_json_envelope` needs `json_errors_everywhere`, which the Rust relay lacks: a
wrong method gets 405 with an empty body, and a path id that is not an integer (`/v1/snapshots/abc`,
`/v1/devices/abc`) gets 400 `text/plain` `Invalid URL: Cannot parse ...` before the token is checked. The client
never sends either. A new relay should declare the capability and meet the envelope.
