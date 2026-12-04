#!/bin/sh
# 画面の通しの確認。リリースビルドを一時ディレクトリのデータで起動し、scripts/ui_check.py で操作する。
# 要るもの：ffmpeg、Python の playwright（pip install playwright && playwright install chromium）、
# ネットワーク（地図のタイルと MapLibre を外から読む）。
# スクリーンショットの置き場所は 1 つ目の引数（無ければ一時ディレクトリ）。
set -eu
cd "$(dirname "$0")/.."

cargo build --release --quiet
TARGET="$(cargo metadata --format-version 1 --no-deps | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
WORK="$(mktemp -d)"
SHOTS="${1:-$(mktemp -d)}"
PORT=18089
PID=""
cleanup() { [ -n "$PID" ] && kill "$PID" 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT

mkdir -p "$WORK/in"
ffmpeg -hide_banner -loglevel error -f lavfi -i "anoisesrc=d=20:c=pink:a=0.05:r=48000" -ac 2 -c:a pcm_s24le "$WORK/in/ZOOM0042.WAV"
ffmpeg -hide_banner -loglevel error -f lavfi -i "testsrc2=s=3000x2000" -frames:v 1 "$WORK/in/IMG_1234.jpg"
# 頭と終わりに 5Hz の大きな揺れ（操作音の代わり）がある録音。編集を開くと、切る候補が欄に入る
ffmpeg -hide_banner -loglevel error -f lavfi -i "anoisesrc=d=40:c=pink:a=0.03:r=48000" \
  -f lavfi -i "aevalsrc=0.5*sin(2*PI*5*t)*(between(t\,0.1\,0.4)+between(t\,38.5\,38.8)):s=48000:d=40" \
  -filter_complex "amix=inputs=2:normalize=0" -ac 2 -c:a pcm_s24le "$WORK/in/RUMBLE.WAV"

FIELDREC_DATA_DIR="$WORK/data" FIELDREC_DEV_NO_AUTH=1 FIELDREC_SERVE_PUBLIC=1 \
  FIELDREC_LISTEN="127.0.0.1:$PORT" "$TARGET/release/fieldrec" >"$WORK/server.log" 2>&1 &
PID=$!
i=0
until curl -fs "http://127.0.0.1:$PORT/healthz" >/dev/null; do
  i=$((i + 1)); [ "$i" -gt 50 ] && { cat "$WORK/server.log"; exit 1; }
  sleep 0.2
done

python3 -I scripts/ui_check.py "http://127.0.0.1:$PORT" "$WORK" "$SHOTS"
