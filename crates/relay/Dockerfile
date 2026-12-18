# syntax=docker/dockerfile:1
# stow-relay container image.
#
# The build context is the root of this repository (the relay depends on `crates/engine` by a path, and the
# workspace manifest lists every crate), so from there:
#   docker build -f crates/relay/Dockerfile -t stow-relay .
#
# Base images are pinned by tag and digest.

FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS build
WORKDIR /src
# The workspace manifest and lock file, and every member crate: cargo needs all members' manifests to load the
# workspace.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p stow-relay --bin stow-relay \
 && install -D -m 0755 target/release/stow-relay /out/stow-relay \
 && install -d -m 0700 /out/data

# Runtime: glibc + libgcc only, no shell, no package manager; runs as uid/gid 65532 ("nonroot").
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:cb87acc574abe719b6e5c547384defa2f7b1f24af9605d3f618cf852495d8be2
COPY --from=build /out/stow-relay /usr/local/bin/stow-relay
# An empty /data owned by the runtime user, so an anonymous or named volume starts writable. A bind mount
# replaces it; that host directory must be writable by uid 65532.
COPY --from=build --chown=65532:65532 /out/data /data
ENV STOW_RELAY_LISTEN=0.0.0.0:18733 \
    STOW_RELAY_DATA_DIR=/data \
    STOW_RELAY_PLAIN_HTTP=lan \
    RUST_LOG=info
USER 65532:65532
VOLUME ["/data"]
EXPOSE 18733
# The image has no curl: the binary's own `healthcheck` does GET /healthz on 127.0.0.1.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/stow-relay", "healthcheck"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/stow-relay"]
CMD ["serve"]
