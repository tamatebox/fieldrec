//! 公開ディレクトリ（静的ファイル一式）を作る。
//!
//! 公開ページは静的ファイルだけで動く。サーバーは録音を足したり直したりしたときに
//! data/recordings.json を書き直すだけで、見る人の数に応じた処理はしない。
//! 英語のページ（en/index.html）は同じ app.js・style.css・data を読み、言葉だけを替える。
//! MP3 は録音ごとに 2 つ：マスタリングした audio/<id>.mp3 と、録ったままの audio/<id>.raw.mp3。
//!
//! 公開をやめた録音（db の hidden）の MP3 と写真は、公開ディレクトリの外の unlisted_dir に、
//! 同じ並び（audio/・photos/）で置く。公開ページのアドレスを知っていても届かず、管理画面の
//! /admin/preview は公開ディレクトリに無ければ unlisted_dir から出す。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::config::Settings;
use crate::db::{self, Photo, Recording};
use crate::sources;

/// 公開ページの HTML・JS・CSS。バイナリに埋め込み、公開ディレクトリに書き出す。
const PUBLIC_ASSETS: &[(&str, &str)] = &[
    ("index.html", include_str!("../web/public/index.html")),
    ("en/index.html", include_str!("../web/public/en/index.html")),
    ("app.js", include_str!("../web/public/app.js")),
    ("style.css", include_str!("../web/public/style.css")),
    // 検索エンジンなどに読ませない（どのページにも noindex を付ける）
    ("robots.txt", include_str!("../web/public/robots.txt")),
];

pub fn audio_rel(id: &str) -> String {
    format!("audio/{id}.mp3")
}

/// 公開ページの「Original」（録ったままの音）。原本を MP3 にしただけのもの（mastering::render_raw）
pub fn raw_rel(id: &str) -> String {
    format!("audio/{id}.raw.mp3")
}

/// 写真の縮小版（small ならサムネイル）。made は縮小版を作った版（photos::VERSION）で、名前に入れる
/// （作り直すとアドレスが変わり、Cloudflare に前の版が残らない）。0 は前にブラウザで縮小した JPEG
pub fn photo_rel(id: &str, position: i64, small: bool, made: i64) -> String {
    let s = if small { "-s" } else { "" };
    if made == 0 {
        format!("photos/{id}-{position}{s}.jpg")
    } else {
        format!("photos/{id}-{position}-v{made}{s}.webp")
    }
}

/// 写真 1 枚の縮小版のファイル（どの版も）が、その名前か。photos/ の中の名前で見る
fn is_photo_file(name: &str, id: &str, position: i64) -> bool {
    let Some(rest) = name.strip_prefix(&format!("{id}-{position}")) else { return false };
    // <ID>-1 と <ID>-10 を取り違えない
    rest.starts_with('.') || rest.starts_with("-s.") || rest.starts_with("-v")
}

/// dir（公開ディレクトリか unlisted_dir）にある、写真の縮小版のファイル（どの版も。dir からの相対パス）
fn photo_files(dir: &Path, id: &str, positions: &[i64]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir.join("photos")) else { return vec![] };
    let mut rels: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| positions.iter().any(|&p| is_photo_file(name, id, p)))
        .map(|name| format!("photos/{name}"))
        .collect();
    rels.sort();
    rels
}

/// 公開をやめた録音の MP3 と写真の置き場所。公開ディレクトリから出さないように、原本の側に置く
/// （_uploads・_deleted と並ぶ。原本の録音のフォルダではないので、ID と取り違えない）
pub fn unlisted_dir(settings: &Settings) -> PathBuf {
    settings.originals_dir.join("_unlisted")
}

/// 録音の公開のファイル（MP3・写真）を置く場所。公開をやめていれば unlisted_dir
pub fn files_dir(settings: &Settings, hidden: bool) -> PathBuf {
    if hidden { unlisted_dir(settings) } else { settings.public_dir.clone() }
}

/// dir にある録音の公開のファイル（dir からの相対パス。写真はどの版も）
fn file_rels(dir: &Path, id: &str, positions: &[i64]) -> Vec<String> {
    let mut rels = vec![audio_rel(id), raw_rel(id)];
    rels.extend(photo_files(dir, id, positions));
    rels
}

/// dst を作るあいだの作りかけの名前（dst の隣）。名前に乱数を入れ、公開ディレクトリに置いても
/// アドレスを推し量れないようにする（作っている途中で公開をやめても、作りかけは公開ディレクトリに残るので）
pub fn tmp_for(dst: &Path) -> PathBuf {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("乱数が取れません");
    let mut name = dst.as_os_str().to_owned();
    name.push(format!(".{}.tmp", b.iter().map(|x| format!("{x:02x}")).collect::<String>()));
    PathBuf::from(name)
}

/// src を dst に移し、前のものがあれば置き換える。別のファイルシステム（公開ディレクトリと原本は
/// 別のディスクでよい）なら、dst の隣に写してから名前を替え、src を消す（途中で止まっても dst は前のまま）。
pub fn move_replacing(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let mut part = dst.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let copied = std::fs::copy(src, &part).and_then(|_| std::fs::File::open(&part)?.sync_all());
    if let Err(e) = copied.and_then(|_| std::fs::rename(&part, dst)) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::remove_file(src)
}

/// 録音の公開のファイルを、公開ディレクトリと unlisted_dir の間で移す（hide なら unlisted_dir へ）。
/// 無いファイル（raw をまだ作っていないなど）は飛ばす。途中で失敗したら、移した分を戻してから失敗を返す。
pub fn move_files(settings: &Settings, id: &str, positions: &[i64], hide: bool) -> std::io::Result<()> {
    let (from, to) = (files_dir(settings, !hide), files_dir(settings, hide));
    let mut moved = Vec::new();
    for rel in file_rels(&from, id, positions) {
        let src = from.join(&rel);
        if !src.is_file() {
            continue;
        }
        if let Err(e) = move_replacing(&src, &to.join(&rel)) {
            for rel in moved.iter().rev() {
                let _ = move_replacing(&to.join(rel), &from.join(rel));
            }
            return Err(e);
        }
        moved.push(rel);
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 中身の短いハッシュ（FNV-1a 64bit の上 40bit を 16 進 10 桁）。アドレスに付けてキャッシュを分けるだけなので、
/// 暗号のハッシュでなくてよい
fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:010x}", h >> 24)
}

/// HTML が読む CSS と JS のアドレスに、中身のハッシュを付ける（style.css → style.css?v=<ハッシュ>）。
/// HTML は Cloudflare の既定ではキャッシュされずいつも新しいものが届くので、CSS・JS を変えると
/// 新しいアドレスを読み、キャッシュに残った前のもの（同じアドレスなら最大で数時間）と混ざらない
fn with_versions(html: &str) -> String {
    let mut out = html.to_string();
    for (name, body) in PUBLIC_ASSETS {
        if name.ends_with(".js") || name.ends_with(".css") {
            out = out.replace(&format!("{name}\""), &format!("{name}?v={}\"", short_hash(body)));
        }
    }
    out
}

/// 埋め込んだ HTML などを公開ディレクトリへ写す（中身が変わったときだけ）。HTML は CSS・JS の
/// アドレスにハッシュを付けて書く
pub fn sync_static(public_dir: &Path) -> std::io::Result<()> {
    for (name, body) in PUBLIC_ASSETS {
        let body = if name.ends_with(".html") { with_versions(body) } else { body.to_string() };
        let dst = public_dir.join(name);
        if std::fs::read(&dst).ok().as_deref() != Some(body.as_bytes()) {
            write_atomic(&dst, body.as_bytes())?;
        }
    }
    Ok(())
}

/// raw は録ったままの MP3 が公開ディレクトリにあるか（作り終える前や、作れなかったときは無い）。
pub fn feature(rec: &Recording, pics: &[Photo], raw: bool) -> Value {
    // 公開中の MP3 は、原本の頭をこれだけ切ってある（仕上げ版から作ったときは 0）。
    // raw と切り替えたとき、同じ場面から続けて鳴らすのに使う
    let raw_offset = rec.mastering["plan"]["trim_start"].as_f64().unwrap_or(0.0);
    json!({
        "type": "Feature",
        "geometry": { "type": "Point", "coordinates": [rec.lon, rec.lat] },
        "properties": {
            "id": rec.id,
            "title": rec.title,
            "sources": rec.sources,
            "details": rec.details,
            "tags": rec.tags,
            "note": rec.note,
            "place": rec.place,
            // 英語のページに出す文。無い項目は、英語のページでも日本語のまま出す
            "en": rec.en,
            "date": rec.recorded_on,
            "duration": (rec.duration.unwrap_or(0.0) * 10.0).round() / 10.0,
            "audio": audio_rel(&rec.id),
            "raw": raw.then(|| raw_rel(&rec.id)),
            "raw_offset": raw_offset,
            "photos": pics.iter().map(|p| json!({
                "src": photo_rel(&rec.id, p.position, false, p.made),
                "thumb": photo_rel(&rec.id, p.position, true, p.made),
                "w": p.width,
                "h": p.height,
            })).collect::<Vec<_>>(),
        },
    })
}

/// 公開中（一度でも MP3 ができ、公開をやめていない）録音の一覧と、分類と項目の定義を書き出す。件数を返す。
/// マスタリングし直している間も、前の MP3 で一覧に残す。
pub fn write_index(settings: &Settings) -> Result<usize, String> {
    let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
    let recs = db::list_published(&conn).map_err(|e| e.to_string())?;
    let mut features = Vec::with_capacity(recs.len());
    for r in &recs {
        let pics = db::photos(&conn, &r.id).map_err(|e| e.to_string())?;
        let raw = settings.public_dir.join(raw_rel(&r.id)).is_file();
        features.push(feature(r, &pics, raw));
    }
    let data = settings.public_dir.join("data");
    let index = json!({ "type": "FeatureCollection", "features": features });
    write_atomic(&data.join("recordings.json"), index.to_string().as_bytes()).map_err(|e| e.to_string())?;
    write_atomic(&data.join("definitions.json"), sources::definitions().to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(recs.len())
}

/// 録音の公開のファイルを消す（公開ディレクトリと unlisted_dir の両方から。写真はどの版も）
pub fn remove_public_files(settings: &Settings, id: &str, positions: &[i64]) {
    for dir in [files_dir(settings, false), files_dir(settings, true)] {
        for rel in file_rels(&dir, id, positions) {
            let _ = std::fs::remove_file(dir.join(&rel));
        }
    }
}

/// 写真 1 枚の公開のファイル（大・小、どの版も）を消す（公開ディレクトリと unlisted_dir の両方から）。
/// 公開したくない写真が残ったままにならないよう、消せなければ失敗を返す（もう無いものは飛ばす）
pub fn remove_public_photo(settings: &Settings, id: &str, position: i64) -> std::io::Result<()> {
    remove_photo_files(settings, id, position, None)
}

/// 写真 1 枚の縮小版のうち、版が made でないもの（作り直す前の版）を消す（公開ディレクトリと unlisted_dir の両方から）
pub fn remove_old_photo_files(
    settings: &Settings,
    id: &str,
    position: i64,
    made: i64,
) -> std::io::Result<()> {
    remove_photo_files(settings, id, position, Some(made))
}

fn remove_photo_files(
    settings: &Settings,
    id: &str,
    position: i64,
    keep: Option<i64>,
) -> std::io::Result<()> {
    let kept: Vec<String> = keep
        .map(|m| vec![photo_rel(id, position, false, m), photo_rel(id, position, true, m)])
        .unwrap_or_default();
    for dir in [files_dir(settings, false), files_dir(settings, true)] {
        for rel in photo_files(&dir, id, &[position]) {
            if kept.contains(&rel) {
                continue;
            }
            match std::fs::remove_file(dir.join(&rel)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    Ok(())
}

/// 公開ディレクトリを作り直し、設定があれば外へ同期する。同時には 1 つだけ動かす。
pub struct Publisher {
    settings: Arc<Settings>,
    lock: Mutex<()>,
}

impl Publisher {
    pub fn new(settings: Arc<Settings>) -> Self {
        Publisher { settings, lock: Mutex::new(()) }
    }

    pub fn rebuild(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = sync_static(&self.settings.public_dir) {
            eprintln!("公開ページの HTML を書けない: {e}");
        }
        match write_index(&self.settings) {
            Ok(n) => eprintln!("公開ディレクトリを書き直した（{n} 件）"),
            Err(e) => eprintln!("公開の一覧を書けない: {e}"),
        }
        let cmd = &self.settings.publish_cmd;
        if !cmd.is_empty() {
            match Command::new("sh").args(["-c", cmd]).output() {
                Ok(out) if out.status.success() => {}
                Ok(out) => eprintln!("公開の同期に失敗した: {}", String::from_utf8_lossy(&out.stderr)),
                Err(e) => eprintln!("公開の同期を起動できない: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiding_moves_the_files_out_of_the_public_directory_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_string_lossy().into_owned();
        let settings = Settings::from_lookup(|k| (k == "FIELDREC_DATA_DIR").then(|| data.clone()));
        let id = "20261215-000001";
        // raw はまだ無い。写真は 1 枚（大・小）で、作り直す前の版のファイルも残っている
        let rels = [
            audio_rel(id),
            photo_rel(id, 0, false, 1),
            photo_rel(id, 0, true, 1),
            photo_rel(id, 0, false, 0),
            photo_rel(id, 0, true, 0),
        ];
        for rel in &rels {
            write_atomic(&settings.public_dir.join(rel), rel.as_bytes()).unwrap();
        }
        // 番号の違う写真（10 番）と、ほかの録音の写真は動かさない
        let others = [photo_rel(id, 10, false, 1), photo_rel("20261215-000002", 0, false, 1)];
        for rel in &others {
            write_atomic(&settings.public_dir.join(rel), rel.as_bytes()).unwrap();
        }
        move_files(&settings, id, &[0], true).unwrap();
        for rel in &rels {
            assert!(!settings.public_dir.join(rel).exists(), "{rel}");
            assert_eq!(std::fs::read(unlisted_dir(&settings).join(rel)).unwrap(), rel.as_bytes());
        }
        assert!(!unlisted_dir(&settings).join(raw_rel(id)).exists());
        for rel in &others {
            assert!(settings.public_dir.join(rel).exists(), "{rel}");
        }
        move_files(&settings, id, &[0], false).unwrap();
        for rel in &rels {
            assert_eq!(std::fs::read(settings.public_dir.join(rel)).unwrap(), rel.as_bytes());
            assert!(!unlisted_dir(&settings).join(rel).exists(), "{rel}");
        }
        // 移せないものがあれば、移した分を戻す（置き場所の写真の場所をファイルでふさぐ）
        std::fs::remove_dir_all(unlisted_dir(&settings).join("photos")).unwrap();
        std::fs::write(unlisted_dir(&settings).join("photos"), b"x").unwrap();
        assert!(move_files(&settings, id, &[0], true).is_err());
        for rel in &rels {
            assert!(settings.public_dir.join(rel).exists(), "{rel}");
        }
        assert!(!unlisted_dir(&settings).join(audio_rel(id)).exists());
        // 消すときは、どちらの場所からも消す
        std::fs::remove_file(unlisted_dir(&settings).join("photos")).unwrap();
        write_atomic(&unlisted_dir(&settings).join(raw_rel(id)), b"raw").unwrap();
        remove_public_files(&settings, id, &[0]);
        for rel in rels.iter().chain([&raw_rel(id)]) {
            assert!(!settings.public_dir.join(rel).exists() && !unlisted_dir(&settings).join(rel).exists());
        }
        for rel in &others {
            assert!(settings.public_dir.join(rel).exists(), "{rel}");
        }
    }

    #[test]
    fn photo_files_are_named_by_version_and_old_versions_can_be_removed() {
        let id = "20261215-000001";
        assert_eq!(photo_rel(id, 2, false, 0), format!("photos/{id}-2.jpg"));
        assert_eq!(photo_rel(id, 2, true, 0), format!("photos/{id}-2-s.jpg"));
        assert_eq!(photo_rel(id, 2, false, 1), format!("photos/{id}-2-v1.webp"));
        assert_eq!(photo_rel(id, 2, true, 1), format!("photos/{id}-2-v1-s.webp"));
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_string_lossy().into_owned();
        let settings = Settings::from_lookup(|k| (k == "FIELDREC_DATA_DIR").then(|| data.clone()));
        // 前の版は公開ディレクトリに、今の版は unlisted_dir にもある
        let old = [photo_rel(id, 2, false, 0), photo_rel(id, 2, true, 0)];
        let new = [photo_rel(id, 2, false, 1), photo_rel(id, 2, true, 1)];
        for rel in old.iter().chain(&new) {
            write_atomic(&settings.public_dir.join(rel), b"x").unwrap();
        }
        write_atomic(&unlisted_dir(&settings).join(&old[0]), b"x").unwrap();
        let other = photo_rel(id, 20, false, 0);
        write_atomic(&settings.public_dir.join(&other), b"x").unwrap();
        remove_old_photo_files(&settings, id, 2, 1).unwrap();
        for rel in &old {
            assert!(!settings.public_dir.join(rel).exists() && !unlisted_dir(&settings).join(rel).exists());
        }
        for rel in new.iter().chain([&other]) {
            assert!(settings.public_dir.join(rel).exists(), "{rel}");
        }
        remove_public_photo(&settings, id, 2).unwrap();
        assert!(new.iter().all(|rel| !settings.public_dir.join(rel).exists()));
        assert!(settings.public_dir.join(&other).exists());
    }

    #[test]
    fn a_move_that_cannot_finish_keeps_the_source() {
        // rename できないとき（ここでは dst が中身のあるディレクトリ）は写す道を通る。最後の名前替えも
        // できないので、写した .part を片付けて失敗し、src は残る
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.mp3");
        std::fs::write(&src, b"new").unwrap();
        let dst = dir.path().join("x").join("a.mp3");
        std::fs::create_dir_all(dst.join("inside")).unwrap();
        assert!(move_replacing(&src, &dst).is_err());
        assert!(src.exists() && !dir.path().join("x").join("a.mp3.part").exists());
        // ふつうは置き換わる
        std::fs::remove_dir_all(&dst).unwrap();
        std::fs::write(&dst, b"old").unwrap();
        move_replacing(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert!(!src.exists());
    }

    fn ids(html: &str) -> Vec<&str> {
        html.split(" id=\"").skip(1).filter_map(|s| s.split('"').next()).collect()
    }

    /// 公開ページは CSS と JS を中身のハッシュ付きのアドレスで読む（変えたら、キャッシュに残った前のものを使わない）
    #[test]
    fn pages_load_css_and_js_by_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        sync_static(dir.path()).unwrap();
        let css = short_hash(include_str!("../web/public/style.css"));
        let js = short_hash(include_str!("../web/public/app.js"));
        assert_eq!(css.len(), 10);
        assert_ne!(css, js);
        for (page, up) in [("index.html", ""), ("en/index.html", "../")] {
            let html = std::fs::read_to_string(dir.path().join(page)).unwrap();
            assert_eq!(html.matches(&format!("href=\"{up}style.css?v={css}\"")).count(), 1, "{page}");
            assert_eq!(html.matches(&format!("src=\"{up}app.js?v={js}\"")).count(), 1, "{page}");
            assert!(!html.contains("style.css\"") && !html.contains("app.js\""), "{page}");
        }
        // CSS と JS は手を入れずに写す。もう一度写しても変わらない
        assert_eq!(
            std::fs::read_to_string(dir.path().join("app.js")).unwrap(),
            include_str!("../web/public/app.js")
        );
        let before = std::fs::read(dir.path().join("index.html")).unwrap();
        sync_static(dir.path()).unwrap();
        assert_eq!(std::fs::read(dir.path().join("index.html")).unwrap(), before);
    }

    #[test]
    fn short_hash_follows_the_content() {
        assert_eq!(short_hash("a"), short_hash("a"));
        assert_ne!(short_hash("a"), short_hash("b"));
        assert!(short_hash("").chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// 日本語と英語のページは同じ app.js が動かすので、要素の id をそろえる
    #[test]
    fn both_pages_have_the_same_elements() {
        let (ja, en) = (PUBLIC_ASSETS[0], PUBLIC_ASSETS[1]);
        assert_eq!((ja.0, en.0), ("index.html", "en/index.html"));
        assert!(ids(ja.1).len() >= 10, "{:?}", ids(ja.1));
        assert_eq!(ids(ja.1), ids(en.1));
        assert!(ja.1.contains("<html lang=\"ja\">") && en.1.contains("<html lang=\"en\">"));
        let noindex = "<meta name=\"robots\" content=\"noindex, nofollow\">";
        assert!(ja.1.contains(noindex) && en.1.contains(noindex));
        // 英語のページは 1 つ下の階層にあるので、CSS と JS は上から読む
        assert!(en.1.contains("href=\"../style.css\"") && en.1.contains("src=\"../app.js\""));
    }

    /// 地図のライブラリ（MapLibre の JS と CSS）は外の CDN から読むので、どのページも integrity で
    /// 中身を確かめ、同じ版・同じ値にそろえる（版を上げるとき、1 つのページだけ直し忘れないように）。
    /// 値が合っているかは、ブラウザで地図が出ることで確かめる（scripts/ui-check.sh）
    #[test]
    fn external_files_are_pinned_by_integrity() {
        fn tags(html: &str) -> Vec<&str> {
            html.split('<')
                // 押して開くだけのリンク（a）は読み込まないので数えない
                .filter(|t| t.contains("https://") && !t.starts_with("a "))
                .map(|t| t.split('>').next().unwrap_or(t))
                .collect()
        }
        let admin = include_str!("../web/admin/index.html");
        let first = tags(PUBLIC_ASSETS[0].1);
        assert_eq!(first.len(), 2, "{first:?}");
        for page in [PUBLIC_ASSETS[0].1, PUBLIC_ASSETS[1].1, admin] {
            assert_eq!(tags(page), first);
        }
        for t in first {
            assert!(t.contains(" integrity=\"sha384-"), "{t}");
            assert!(t.contains(" crossorigin=\"anonymous\""), "{t}");
        }
    }
}
