# Build from the repository root with docker build -f rust/Dockerfile .
FROM rust:1.100-bookworm AS build
WORKDIR /source
COPY assets/logo.svg assets/logo.svg
COPY backend/resources/model-pricing/model_prices_and_context_window.json backend/resources/model-pricing/model_prices_and_context_window.json
COPY rust/Cargo.lock rust/Cargo.toml rust/config.example.toml rust/
COPY rust/src rust/src
COPY rust/tests rust/tests
COPY rust/web rust/web
WORKDIR /source/rust
RUN cargo test --locked && cargo build --locked --release

FROM debian:bookworm-slim
WORKDIR /app
RUN mkdir -p /app/data && chown 10001:10001 /app/data
COPY --from=build /source/rust/target/release/sub2api /usr/local/bin/sub2api
USER 10001:10001
VOLUME ["/app/data"]
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/sub2api"]
CMD ["/app/config.toml"]
