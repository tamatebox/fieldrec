//! 写真の縮小版（大きい写真とサムネイル）を、原本から ffmpeg で作る。
//!
//! 縮小版は「いつでも原本から作り直せるもの」として扱う。大きさや形式を変えたら VERSION を上げる。
//! 起動したとき、作業のスレッドが VERSION より前の縮小版の写真を 1 枚ずつ作り直す（worker::remake_photos）。
//! ファイル名に版を入れる（publish::photo_rel）ので、作り直すとアドレスが変わり、Cloudflare に前の版が残らない。
//!
//! - 大きい写真：長い辺 1600px（切らない）。サムネイル：高さ 300px で、形を 4:3〜200:130 に収めるよう
//!   真ん中で切る（出す枠はどれも横長で、形は 4:3 から 200:130 まで、真ん中を切り抜いて埋めるので、
//!   どの枠でも見える所は切らないときと同じ）。どちらも WebP。元より大きくはしない
//! - 位置情報などのメタデータは出力に入れない（-map_metadata -1。WebP には EXIF も ICC も書かない）
//! - EXIF の向きは ffmpeg が直す
//! - iPhone の HEIC はタイルを並べたグリッドで、[0:v] では左上のタイル 1 枚しか読まれない。
//!   ffprobe がタイルのグリッドのストリームグループを返したら、それ（[0:g:<番号>]）を読む
//! - JPEG は 1/2・1/4 の大きさのまま展開できる（-lowres。長い辺が 1600 を下回らない所まで）。
//!   4800 万画素の JPEG をそのまま展開すると 200MB を超えるので、メモリを抑えるため。HEIC は縮めたまま
//!   展開できない（1200 万画素で 120MB ほど）
//! - 同時に展開するのは 1 枚だけ（LOCK）。アップロードと作り直しが重なっても順に作る

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value;

use crate::mastering::low_priority;

/// 縮小版の版。大きさ・形・形式を変えたら上げる（起動したときに、前の版の写真を作り直す）。
/// 0 は、前にブラウザで縮小していた JPEG（photos/<ID>-<番号>.jpg）
pub const VERSION: i64 = 1;

const LARGE_EDGE: u32 = 1600;
const THUMB_HEIGHT: u32 = 300;
/// サムネイルの形の範囲（幅 / 高さ）。4:3（一覧・詳細・管理画面の枠）から 200:130（地図の点の枠）まで
const THUMB_RATIO: (&str, &str) = ("4/3", "20/13");
const LARGE_QUALITY: &str = "78";
const THUMB_QUALITY: &str = "75";

static LOCK: Mutex<()> = Mutex::new(());

/// 作った大きい写真の大きさ（向きを直した後）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: i64,
    pub height: i64,
}

/// 原本の読み方
#[derive(Debug, PartialEq, Eq)]
struct Source {
    /// フィルタに渡す入力（[0:v] か、タイルのグリッドの [0:g:<番号>]）
    input: String,
    /// -lowres の段（JPEG だけ。0 なら付けない）
    lowres: u32,
}

/// src（原本）から、大きい写真を large に、サムネイルを small に書く（どちらも WebP。あれば置き換える）。
pub fn make(src: &Path, large: &Path, small: &Path) -> Result<Size, String> {
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let source = probe(src)?;
    let (lo, hi) = THUMB_RATIO;
    let ratio = format!("clip(iw/ih\\,{lo}\\,{hi})");
    let graph = format!(
        "{input}scale=w=min({LARGE_EDGE}\\,iw):h=min({LARGE_EDGE}\\,ih):force_original_aspect_ratio=decrease:flags=lanczos,split=2[l][t0];\
         [t0]crop=w=min(iw\\,ih*{ratio}):h=min(iw\\,ih*{ratio})/{ratio},\
         scale=w=-2:h=min({THUMB_HEIGHT}\\,ih):flags=lanczos[t]",
        input = source.input,
    );
    let mut cmd = low_priority("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-y"]);
    if source.lowres > 0 {
        cmd.args(["-lowres", &source.lowres.to_string()]);
    }
    cmd.arg("-i").arg(src).args(["-filter_complex", &graph]);
    for (label, quality, dst) in [("[l]", LARGE_QUALITY, large), ("[t]", THUMB_QUALITY, small)] {
        cmd.args(["-map", label, "-map_metadata", "-1", "-frames:v", "1", "-c:v", "libwebp"])
            .args(["-quality", quality, "-f", "webp"])
            .arg(dst);
    }
    let out = cmd.output().map_err(|e| format!("ffmpeg を起動できません: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(large);
        let _ = std::fs::remove_file(small);
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.trim().chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        // メモリの上限を超えて止められたときは、stderr が空のことがある
        return Err(if tail.is_empty() {
            "写真を縮小できません（大きすぎるかもしれません）".into()
        } else {
            tail
        });
    }
    // 大きさを読めなければ、作ったものを残さない（呼ぶ側は Err なら何も無いとみなす）
    size_of(large).inspect_err(|_| {
        let _ = std::fs::remove_file(large);
        let _ = std::fs::remove_file(small);
    })
}

/// 原本を読み、どう読むか決める。写真として読めなければエラー。
fn probe(src: &Path) -> Result<Source, String> {
    let json = ffprobe(src, true).or_else(|_| ffprobe(src, false))?;
    source_of(&json)
}

/// ffprobe の出力。show_groups が true なら、ストリームグループも出す（-show_stream_groups の無い
/// 前の ffprobe は失敗するので、呼ぶ側で付けずに読み直す）
fn ffprobe(src: &Path, show_groups: bool) -> Result<Value, String> {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-show_streams"]);
    if show_groups {
        cmd.arg("-show_stream_groups");
    }
    cmd.args(["-of", "json"]).arg(src);
    let out = cmd.output().map_err(|e| format!("ffprobe を起動できません: {e}"))?;
    if !out.status.success() {
        return Err("写真として読めません".into());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe の出力が読めません: {e}"))
}

fn source_of(json: &Value) -> Result<Source, String> {
    let streams = json["streams"].as_array().map(Vec::as_slice).unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or_else(|| "写真として読めません".to_string())?;
    // タイルのグリッド（HEIC）。最初のものが写真の本体（後ろのものは HDR のゲインマップなど）
    let grid = json["stream_groups"]
        .as_array()
        .and_then(|gs| {
            gs.iter().find(|g| g["type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case("tile grid")))
        })
        .and_then(|g| g["index"].as_u64());
    if let Some(i) = grid {
        return Ok(Source { input: format!("[0:g:{i}]"), lowres: 0 });
    }
    let mut lowres = 0;
    if video["codec_name"] == "mjpeg" {
        let w = video["width"].as_u64().unwrap_or(0);
        let h = video["height"].as_u64().unwrap_or(0);
        let mut long = w.max(h);
        while lowres < 2 && long / 2 >= u64::from(LARGE_EDGE) {
            lowres += 1;
            long /= 2;
        }
    }
    let index = video["index"].as_u64().unwrap_or(0);
    Ok(Source { input: format!("[0:{index}]"), lowres })
}

/// 作った画像の大きさ
fn size_of(path: &Path) -> Result<Size, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe を起動できません: {e}"))?;
    let v: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe の出力が読めません: {e}"))?;
    let s = &v["streams"][0];
    match (s["width"].as_i64(), s["height"].as_i64()) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Ok(Size { width, height }),
        _ => Err("作った写真の大きさが読めません".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_heic_grid_is_read_as_a_whole_and_a_large_jpeg_is_decoded_small() {
        // iPhone の HEIC：タイルのストリームがいくつもあり、最初のグリッドが写真の本体
        let heic = json!({
            "streams": [{"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 512, "height": 512}],
            "stream_groups": [
                {"index": 0, "type": "Tile Grid"}, {"index": 1, "type": "Tile Grid"}
            ]
        });
        assert_eq!(source_of(&heic).unwrap(), Source { input: "[0:g:0]".into(), lowres: 0 });
        let jpeg = |w: u64, h: u64| json!({"streams": [{"index": 0, "codec_type": "video", "codec_name": "mjpeg", "width": w, "height": h}]});
        // 5712×4284 は半分（2856）、8064×6048 は 1/4（2016）まで。1600 を下回らない
        assert_eq!(source_of(&jpeg(5712, 4284)).unwrap().lowres, 1);
        assert_eq!(source_of(&jpeg(4284, 8064)).unwrap().lowres, 2);
        assert_eq!(source_of(&jpeg(3000, 2000)).unwrap().lowres, 0);
        assert_eq!(source_of(&jpeg(12000, 9000)).unwrap().lowres, 2);
        // PNG などは縮めずに読む。画像のストリームが無ければ断る
        let png = json!({"streams": [{"index": 0, "codec_type": "video", "codec_name": "png", "width": 4000, "height": 3000}]});
        assert_eq!(source_of(&png).unwrap(), Source { input: "[0:0]".into(), lowres: 0 });
        assert!(source_of(&json!({"streams": [{"index": 0, "codec_type": "audio"}]})).is_err());
    }

    #[test]
    fn makes_a_large_photo_and_a_thumbnail_without_metadata() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("ffmpeg が無いので飛ばす");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("in.jpg");
        let (large, small) = (dir.path().join("l.webp"), dir.path().join("s.webp"));
        // （元の幅・高さ）→（大きい方、サムネイル）
        for ((w, h), big, thumb) in [
            // 長い辺 1600 に縮める。3:2 はサムネイルの形の範囲に入るので切らず、高さ 300
            ((3000, 2000), (1600, 1067), (450, 300)),
            // 縦長はサムネイルを 4:3 に、16:9 は 20:13 に真ん中で切る
            ((1500, 2000), (1200, 1600), (400, 300)),
            ((4000, 2250), (1600, 900), (462, 300)),
            // 小さい写真は大きくしない（切るだけ）
            ((200, 300), (200, 300), (200, 150)),
        ] {
            let ok = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=s={w}x{h}"),
                    "-frames:v",
                    "1",
                ])
                .arg(&src)
                .status()
                .unwrap();
            assert!(ok.success());
            let made = make(&src, &large, &small).unwrap();
            assert_eq!((made.width, made.height), big, "{w}x{h}");
            let s = size_of(&small).unwrap();
            assert_eq!((s.width, s.height), thumb, "{w}x{h}");
            assert_eq!(&std::fs::read(&large).unwrap()[8..12], b"WEBP");
        }
        // 写真でないものは断る（作りかけも残さない）
        std::fs::write(&src, b"not a picture").unwrap();
        let (large, small) = (dir.path().join("l2.webp"), dir.path().join("s2.webp"));
        assert!(make(&src, &large, &small).is_err());
        assert!(!large.exists() && !small.exists());
    }
}
