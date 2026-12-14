# Builds this repo's textpod from source with monolith built in, so web pages save
# without a separate monolith install.
FROM rust:alpine AS build

# C toolchain for ring and aws-lc-rs (TLS crypto); cmake and perl are aws-lc's build fallbacks
RUN apk add --no-cache musl-dev perl make cmake

WORKDIR /src
COPY . .
# rust-toolchain.toml picks the Rust version. The cache mounts keep downloaded crates and
# compiled dependencies between builds; the binary is copied out of the cached target dir.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --features monolith \
    && cp target/release/textpod /textpod

FROM alpine
COPY --from=build /textpod /usr/bin/textpod

# tzdata for local timestamps (set TZ); curl for the health check
RUN apk add --no-cache tzdata curl

WORKDIR /app/notes

HEALTHCHECK --interval=60s --retries=3 --timeout=1s \
CMD curl --silent --fail http://localhost:3000/ || exit 1

ENTRYPOINT ["textpod"]
CMD ["-p", "3000", "-l", "0.0.0.0"]
