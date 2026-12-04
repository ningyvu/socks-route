# syntax=docker/dockerfile:1
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1.85-bookworm AS build
ARG BUILDARCH
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) triplet=x86_64-linux-gnu; target=x86_64-unknown-linux-gnu ;; \
      arm64) triplet=aarch64-linux-gnu; target=aarch64-unknown-linux-gnu ;; \
      *) echo "Unsupported image architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    stripper=strip; \
    if [ "$BUILDARCH" != "$TARGETARCH" ]; then \
      case "$TARGETARCH" in amd64) deb_arch=amd64 ;; arm64) deb_arch=arm64 ;; esac; \
      apt-get update; \
      apt-get install -y --no-install-recommends "gcc-$triplet" "libc6-dev-$deb_arch-cross"; \
      rustup target add "$target"; \
      linker_var="$(printf '%s' "CARGO_TARGET_${target}_LINKER" | tr '[:lower:]-' '[:upper:]_')"; \
      export "$linker_var=$triplet-gcc"; \
      stripper="$triplet-strip"; \
    fi; \
    cargo build --release --locked --target "$target"; \
    install -D "target/$target/release/socks-route" /out/socks-route; \
    "$stripper" /out/socks-route

FROM docker.io/library/debian:bookworm-slim
COPY --from=build /out/socks-route /usr/local/bin/socks-route
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/socks-route"]
CMD ["--config", "/etc/socks-route/config.toml"]
