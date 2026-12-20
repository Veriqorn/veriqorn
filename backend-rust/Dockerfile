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
    cp "target/$target/release/veriqorn-rust-runs-reader" /out/veriqorn-rust

FROM scratch
COPY --from=build /out/veriqorn-rust /veriqorn-rust
COPY backend-rust/THIRD-PARTY-NOTICES.txt /licenses/THIRD-PARTY-NOTICES.txt
USER 65532:65532
ENTRYPOINT ["/veriqorn-rust"]
