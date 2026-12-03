# 1 つのバイナリ（musl で静的リンク）と ffmpeg だけの小さなイメージ
FROM rust:1.99-alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY src ./src
COPY web ./web
ENV CARGO_TARGET_DIR=/src/target
RUN cargo build --release --locked && cp target/release/fieldrec /fieldrec

FROM alpine:3.24
# 真のピークを見るリミッターと測定に soxr を使う。無ければ処理がすべて失敗するので、ここで止める
RUN apk add --no-cache ffmpeg && ffmpeg -hide_banner -buildconf | grep -q -- --enable-libsoxr
COPY --from=build /fieldrec /usr/local/bin/fieldrec
ENV FIELDREC_LISTEN=0.0.0.0:8080 \
    FIELDREC_DATA_DIR=/data \
    FIELDREC_ORIGINALS_DIR=/originals \
    FIELDREC_PUBLIC_DIR=/public
USER 1000:1000
EXPOSE 8080
CMD ["fieldrec"]
