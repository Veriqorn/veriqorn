ARG RUST_BUILDER_IMAGE
FROM ${RUST_BUILDER_IMAGE} AS build

ARG TARGETARCH
WORKDIR /src
COPY backend-rust/Cargo.toml backend-rust/Cargo.lock ./
COPY backend-rust/src ./src
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl ;; \
      *) echo "Unsupported Rust image architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    test "$(rustc -vV | sed -n 's/^host: //p')" = "$target"; \
    cargo fetch --locked --target "$target"; \
    cargo build --locked --offline --release --target "$target"; \
    mkdir /out; \
    cp "target/$target/release/veriqorn-rust-runs-reader" /out/veriqorn-rust; \
    cp "target/$target/release/veriqorn-server" /out/veriqorn-server; \
    mkdir -p -m 1777 /out/server-files/tmp

# The public API server: docker build --target server
FROM scratch AS server
COPY --from=build /out/veriqorn-server /veriqorn-server
# An empty /tmp, for uploads while they are imported.
COPY --from=build /out/server-files/ /
COPY backend-rust/THIRD-PARTY-NOTICES.txt /licenses/THIRD-PARTY-NOTICES.txt
COPY backend-rust/src/server/domains/trace_viewer/LICENSES.txt /licenses/TRACE-VIEWER-NOTICES.txt
# Relative repository paths, such as backend/src, are resolved against this, as
# Bun resolved them against its workspace.
WORKDIR /app
ENV NODE_ENV=production
USER 65532:65532
EXPOSE 3001
ENTRYPOINT ["/veriqorn-server"]

# The sidecar of the Bun backend. It stays last, so it is the default target.
FROM scratch
COPY --from=build /out/veriqorn-rust /veriqorn-rust
COPY backend-rust/THIRD-PARTY-NOTICES.txt /licenses/THIRD-PARTY-NOTICES.txt
USER 65532:65532
ENTRYPOINT ["/veriqorn-rust"]
