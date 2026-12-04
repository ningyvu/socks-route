# syntax=docker/dockerfile:1
FROM docker.io/library/rust:1.85-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && strip target/release/socks-route

FROM docker.io/library/debian:bookworm-slim
COPY --from=build /src/target/release/socks-route /usr/local/bin/socks-route
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/socks-route"]
CMD ["--config", "/etc/socks-route/config.toml"]
