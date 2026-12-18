#!/bin/sh
# A `cmd` target around crates/relay's binary: it checks the cmd launcher itself and shows what a handshake looks like.
# Run in crates/relay-conformance:
#   STOW_CONFORMANCE_TARGET=cmd STOW_CONFORMANCE_CMD=scripts/rust-relay.sh \
#   STOW_CONFORMANCE_CAPS=restart,kill_restart,limits,admin,ws_server_idle \
#   STOW_RELAY_BIN="$PWD/../relay/target/debug/stow-relay" cargo test
# The STOW_RELAY_TEST_* overrides the launcher sets reach the relay through the environment.
set -eu
bin="${STOW_RELAY_BIN:?set STOW_RELAY_BIN to crates/relay/target/debug/stow-relay}"
dir="$STOW_CONFORMANCE_DATA_DIR"
port="$STOW_CONFORMANCE_PORT"
token_file="$dir/admin-token"
[ -f "$token_file" ] || head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$token_file"
STOW_RELAY_DATA_DIR="$dir/data" STOW_RELAY_LISTEN="127.0.0.1:$port" STOW_RELAY_ADMIN_TOKEN_FILE="$token_file" \
  STOW_RELAY_BACKUP_INTERVAL_SECS=0 RUST_LOG=warn "$bin" serve >&2 &
pid=$!
trap 'kill -TERM $pid 2>/dev/null; wait $pid; exit 0' TERM INT
i=0
until curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; do
  i=$((i + 1))
  [ $i -lt 400 ] || { echo "the relay did not start" >&2; exit 1; }
  kill -0 $pid 2>/dev/null || exit 1
  sleep 0.05
done
printf '{"url":"http://127.0.0.1:%s","admin_token":"%s"}\n' "$port" "$(cat "$token_file")"
wait $pid
