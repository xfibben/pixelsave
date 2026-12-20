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

# yt-dlp (YouTube y mas de mil webs) y Deno, que yt-dlp necesita para YouTube.
# Se comprueba la suma SHA-256 de cada descarga.
FROM debian:trixie-slim AS tools
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /tools
RUN set -eu; \
    case "${TARGETARCH:-amd64}" in \
      amd64) ytdlp=yt-dlp_linux; deno=deno-x86_64-unknown-linux-gnu.zip ;; \
      arm64) ytdlp=yt-dlp_linux_aarch64; deno=deno-aarch64-unknown-linux-gnu.zip ;; \
      *) echo "Arquitectura no soportada: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    url=https://github.com/yt-dlp/yt-dlp/releases/latest/download; \
    curl -fsSLO "$url/$ytdlp"; \
    curl -fsSL "$url/SHA2-256SUMS" | grep " $ytdlp\$" | sha256sum -c -; \
    mv "$ytdlp" yt-dlp && chmod 755 yt-dlp; \
    url=https://github.com/denoland/deno/releases/latest/download; \
    curl -fsSLO "$url/$deno"; \
    echo "$(curl -fsSL "$url/$deno.sha256sum" | cut -d' ' -f1)  $deno" | sha256sum -c -; \
    unzip -q "$deno" && rm "$deno"

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates chromium curl ffmpeg tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 pixelsave \
    && install -d -o pixelsave -g pixelsave /data
COPY --from=build /pixelsave /usr/local/bin/pixelsave
COPY --from=tools /tools/deno /usr/local/bin/deno
# Propiedad del usuario de la app para que yt-dlp pueda actualizarse solo (yt-dlp -U).
COPY --from=tools --chown=10001:10001 /tools/yt-dlp /opt/yt-dlp/yt-dlp
ENV PATH="/opt/yt-dlp:$PATH"
USER pixelsave
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=5s --start-period=10s \
    CMD curl -fsS "http://127.0.0.1:${PORT:-8080}/healthz" || exit 1
# tini recoge los procesos huerfanos que deja Chromium.
ENTRYPOINT ["tini", "--", "pixelsave"]
