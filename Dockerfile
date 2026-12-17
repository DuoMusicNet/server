# syntax=docker/dockerfile:1
# Native BuildKit runner per architecture. The final node has no JS runtime.
FROM rust:1.98.0-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools python3 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add "$(rustc -vV | sed -n 's/^host: //p' | sed 's/-gnu$/-musl/')"
WORKDIR /build
COPY core-rust/Cargo.toml core-rust/Cargo.lock core-rust/build.rs ./
COPY core-rust/src ./src
COPY core-rust/protocol ./protocol
COPY docs/openapi.json docs/module-openapi.json /docs/
COPY packaging/collect-licenses.py /collect.py
COPY LICENSE /copyright
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    target=$(rustc -vV | sed -n 's/^host: //p' | sed 's/-gnu$/-musl/') && \
    RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes --remap-path-prefix=/usr/local/cargo=/cargo" \
    CC=musl-gcc CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build --release --target "$target" --locked -j 3 && \
    mkdir -p /export/licenses && \
    cp "target/$target/release/duomusic-core" /export/duomusic-core && \
    if readelf -l /export/duomusic-core | grep -q INTERP; then echo "Expected a static executable" >&2; exit 1; fi && \
    /export/duomusic-core --capabilities >/export/build.json && \
    python3 /collect.py /export/licenses/rust && \
    cp /usr/share/doc/musl/copyright /export/licenses/rust/MUSL-COPYRIGHT && \
    cp /copyright /export/licenses/LICENSE
FROM scratch AS native-output
COPY --from=build /export/ /

FROM debian:bookworm-slim AS node
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data duomusic \
    && install -d -o duomusic -m 700 /data && mkdir /music
COPY --from=build /export/duomusic-core /usr/local/bin/duomusic-core
COPY --from=build /export/licenses /usr/share/doc/duomusic/licenses
ENV DATA_DIR=/data MUSIC_DIR=/music CORE_LISTEN=0.0.0.0:3000 PRIVATE_ARTWORK=true
USER duomusic
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=6s --start-period=20s CMD ["duomusic-core", "--healthcheck"]
ENTRYPOINT ["duomusic-core"]
