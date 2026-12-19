# 1 つのバイナリ（musl で静的リンク）と ffmpeg だけの小さなイメージ
FROM rust:1.100-alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY src ./src
COPY web ./web
ENV CARGO_TARGET_DIR=/src/target
RUN cargo build --release --locked && cp target/release/fieldrec /fieldrec

# この段の名前（runtime）は release.yml がキャッシュを使わない段として指す。
# ffmpeg は Alpine の community にあり、次の Alpine が出るとこの版では直されなくなる（README「更新」）
FROM alpine:3.25 AS runtime
# 元イメージに入っているパッケージ（OpenSSL・zlib・busybox など）は apk add では上がらないので、先に上げる。
# 真のピークを見るリミッターと測定に soxr を、写真の縮小版に libwebp を使う。無ければ処理がすべて失敗するので、ここで止める
RUN apk upgrade --no-cache && apk add --no-cache ffmpeg \
    && ffmpeg -hide_banner -buildconf | grep -q -- --enable-libsoxr \
    && ffmpeg -hide_banner -encoders | grep -q libwebp
COPY --from=build /fieldrec /usr/local/bin/fieldrec
ENV FIELDREC_LISTEN=0.0.0.0:8080 \
    FIELDREC_DATA_DIR=/data \
    FIELDREC_ORIGINALS_DIR=/originals \
    FIELDREC_PUBLIC_DIR=/public
USER 1000:1000
EXPOSE 8080
CMD ["fieldrec"]
