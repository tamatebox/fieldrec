//! 公開ディレクトリ（静的ファイル一式）を作る。
//!
//! 公開ページは静的ファイルだけで動く。サーバーは録音を足したり直したりしたときに
//! data/recordings.json を書き直すだけで、見る人の数に応じた処理はしない。
//! 英語のページ（en/index.html）は同じ app.js・style.css・data を読み、言葉だけを替える。
//! MP3 は録音ごとに 2 つ：マスタリングした audio/<id>.mp3 と、録ったままの audio/<id>.raw.mp3。

use std::path::Path;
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

pub fn photo_rel(id: &str, position: i64, small: bool) -> String {
    format!("photos/{id}-{position}{}.jpg", if small { "-s" } else { "" })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 埋め込んだ HTML などを公開ディレクトリへ写す（中身が変わったときだけ）。
pub fn sync_static(public_dir: &Path) -> std::io::Result<()> {
    for (name, body) in PUBLIC_ASSETS {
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
                "src": photo_rel(&rec.id, p.position, false),
                "thumb": photo_rel(&rec.id, p.position, true),
                "w": p.width,
                "h": p.height,
            })).collect::<Vec<_>>(),
        },
    })
}

/// 公開中（一度でも MP3 ができた）録音の一覧と、分類と項目の定義を書き出す。件数を返す。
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

pub fn remove_public_files(settings: &Settings, id: &str, positions: &[i64]) {
    let mut rels = vec![audio_rel(id), raw_rel(id)];
    for &p in positions {
        rels.push(photo_rel(id, p, false));
        rels.push(photo_rel(id, p, true));
    }
    for rel in rels {
        let _ = std::fs::remove_file(settings.public_dir.join(rel));
    }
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

    fn ids(html: &str) -> Vec<&str> {
        html.split(" id=\"").skip(1).filter_map(|s| s.split('"').next()).collect()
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
                .filter(|t| t.contains("https://"))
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
