# syntax=docker/dockerfile:1
FROM rust:1-trixie AS source
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
# Dependencias en su propia capa: solo se descargan de nuevo si cambia Cargo.lock.
RUN mkdir src && touch src/main.rs && cargo fetch --locked
COPY src ./src
COPY static ./static

# docker build --target test .
FROM source AS test
RUN --mount=type=cache,target=/app/target,id=pixelsave-test \
    cargo test --locked

FROM source AS build
RUN --mount=type=cache,target=/app/target,id=pixelsave-release \
    cargo build --release --locked && cp target/release/pixelsave /pixelsave

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates chromium curl ffmpeg tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 pixelsave \
    && install -d -o pixelsave -g pixelsave /data
COPY --from=build /pixelsave /usr/local/bin/pixelsave
USER pixelsave
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=5s --start-period=10s \
    CMD curl -fsS "http://127.0.0.1:${PORT:-8080}/healthz" || exit 1
# tini recoge los procesos huerfanos que deja Chromium.
ENTRYPOINT ["tini", "--", "pixelsave"]
