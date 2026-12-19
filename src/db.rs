//! SQLite。接続はリクエストごと・スレッドごとに開いて閉じる（開くのは軽い）。
//!
//! やり直し（マスタリングをもう一度）を積むたびに rev を 1 増やす。ワーカーは始めたときの rev を覚え、
//! 結果は rev が同じときだけ書く。plan・analysis は、読んだ Recording から書き戻さない
//! （その間に別の要求やワーカーが書いた値を消さないように）。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::analysis::{self, Analysis};
use crate::plan::Overrides;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS recordings (
    id            TEXT PRIMARY KEY,
    title         TEXT NOT NULL,
    -- 音の分類（sources.rs のキーの並び、先頭が主な音）
    sources       TEXT NOT NULL DEFAULT '[]',
    details       TEXT NOT NULL DEFAULT '{}',
    tags          TEXT NOT NULL DEFAULT '[]',
    note          TEXT NOT NULL DEFAULT '',
    -- 位置。まだ無ければ NULL
    lat           REAL,
    lon           REAL,
    place         TEXT NOT NULL DEFAULT '',
    recorded_on   TEXT NOT NULL,
    -- 原本の音声のファイル名。まだ無ければ ''
    audio_file    TEXT NOT NULL DEFAULT '',
    audio_name    TEXT NOT NULL DEFAULT '',
    duration      REAL,
    mastering     TEXT NOT NULL DEFAULT '{}',
    status        TEXT NOT NULL,
    error         TEXT NOT NULL DEFAULT '',
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    -- 原本の測定（analysis.rs）。原本は変わらないので使い回す
    analysis      TEXT NOT NULL DEFAULT '{}',
    -- 管理画面での上書き（plan.rs の Overrides）
    plan          TEXT NOT NULL DEFAULT '{}',
    -- 上げた仕上げ版（MasterFile の並び、古い順）
    masters       TEXT NOT NULL DEFAULT '[]',
    -- やり直しの世代
    rev           INTEGER NOT NULL DEFAULT 0,
    -- 公開中の MP3 を作った rev。NULL ならまだ公開していない
    published_rev INTEGER,
    -- 公開をやめた（1）。MP3 と写真は公開ディレクトリの外（publish::unlisted_dir）に置く
    hidden        INTEGER NOT NULL DEFAULT 0,
    -- 英語のページに出す文（records::validate_en。キーは title・place・note と言葉の項目）
    en            TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS photos (
    recording_id TEXT NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    file         TEXT NOT NULL,
    name         TEXT NOT NULL DEFAULT '',
    -- 公開の大きい写真の大きさ（向きを直した後）
    width        INTEGER NOT NULL,
    height       INTEGER NOT NULL,
    -- 縮小版を作った版（photos::VERSION。0 は前にブラウザで縮小した JPEG）。公開のファイル名に入る
    made         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (recording_id, position)
);
";

/// 音声か位置がまだ無い。処理も公開もせず、そろったら処理中にする（start_if_ready）
pub const WAITING: &str = "waiting";
pub const PROCESSING: &str = "processing";
pub const READY: &str = "ready";
pub const FAILED: &str = "failed";

#[derive(Debug, Clone, Serialize)]
pub struct Recording {
    pub id: String,
    pub title: String,
    /// 音の分類（先頭が主な音）
    pub sources: Vec<String>,
    pub details: Map<String, Value>,
    pub tags: Vec<String>,
    pub note: String,
    /// 位置（まだ無ければ None）
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub place: String,
    pub recorded_on: String,
    /// 原本の音声のファイル名（まだ無ければ空）
    pub audio_file: String,
    pub audio_name: String,
    pub duration: Option<f64>,
    /// 受領書：実際に使った計画・測った値・警告（mastering.rs）
    pub mastering: Value,
    pub status: String,
    pub error: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub analysis: Option<Analysis>,
    pub plan: Overrides,
    pub masters: Vec<MasterFile>,
    pub rev: i64,
    pub published_rev: Option<i64>,
    /// 公開をやめた（MP3 ができていても公開の一覧に載せず、公開のファイルは publish::unlisted_dir に置く）
    pub hidden: bool,
    /// 英語のページに出す文（無い項目は日本語のまま出す）
    pub en: Map<String, Value>,
}

impl Recording {
    pub fn has_audio(&self) -> bool {
        !self.audio_file.is_empty()
    }
}

/// 仕上げ版（自分で仕上げて上げたファイル）。原本のフォルダに master-<n>.<拡張子> で置き、消さない。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MasterFile {
    pub file: String,
    /// 元のファイル名
    pub name: String,
    pub uploaded_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Photo {
    pub position: i64,
    /// 原本のファイル名（原本のフォルダの中）
    pub file: String,
    /// 元のファイル名
    pub name: String,
    /// 公開の大きい写真の大きさ
    pub width: i64,
    pub height: i64,
    /// 縮小版を作った版（photos::VERSION）。公開のファイル名に入る（publish::photo_rel）
    pub made: i64,
}

pub type Result<T> = rusqlite::Result<T>;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// 今の形の列。前の形（列が足りない、位置が必須）の DB は読み替えずに断る。形をまとめたときには、
/// 使っている DB がまだ無かったので、移す手順は持たない
const COLUMNS: &[&str] = &["sources", "analysis", "plan", "masters", "rev", "published_rev"];

/// 使い始めた後に足した列。無ければ既定の値で足す（ほかの列と値には触らない）
const ADDED: &[(&str, &str)] =
    &[("en", "TEXT NOT NULL DEFAULT '{}'"), ("hidden", "INTEGER NOT NULL DEFAULT 0")];

/// 写真の表に、使い始めた後に足した列
const ADDED_PHOTOS: &[(&str, &str)] = &[("made", "INTEGER NOT NULL DEFAULT 0")];

pub fn init(path: &Path) -> std::result::Result<(), String> {
    let conn = open(path).map_err(|e| e.to_string())?;
    conn.pragma_update(None, "journal_mode", "WAL").map_err(|e| e.to_string())?;
    conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    let cols: Vec<(String, bool)> = conn
        .prepare("SELECT name, \"notnull\" FROM pragma_table_info('recordings')")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .map_err(|e| e.to_string())?;
    let has = |name: &str| cols.iter().any(|(c, _)| c == name);
    let lat_optional = cols.iter().any(|(c, notnull)| c == "lat" && !notnull);
    if !COLUMNS.iter().all(|c| has(c)) || !lat_optional {
        return Err(format!(
            "{} は前の形の DB です。読み替えられないので、別の場所で始めてください",
            path.display()
        ));
    }
    for (name, decl) in ADDED {
        if !has(name) {
            conn.execute_batch(&format!("ALTER TABLE recordings ADD COLUMN {name} {decl}"))
                .map_err(|e| e.to_string())?;
        }
    }
    let photo_cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('photos')")
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    for (name, decl) in ADDED_PHOTOS {
        if !photo_cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE photos ADD COLUMN {name} {decl}"))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn json_col<T: serde::de::DeserializeOwned + Default>(row: &Row, col: &str) -> Result<T> {
    let raw: String = row.get(col)?;
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

fn recording(row: &Row) -> Result<Recording> {
    Ok(Recording {
        id: row.get("id")?,
        title: row.get("title")?,
        sources: json_col(row, "sources")?,
        details: json_col(row, "details")?,
        tags: json_col(row, "tags")?,
        note: row.get("note")?,
        lat: row.get("lat")?,
        lon: row.get("lon")?,
        place: row.get("place")?,
        recorded_on: row.get("recorded_on")?,
        audio_file: row.get("audio_file")?,
        audio_name: row.get("audio_name")?,
        duration: row.get("duration")?,
        mastering: json_col(row, "mastering")?,
        status: row.get("status")?,
        error: row.get("error")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        // 測り方が変わっていたら、測っていないものとして扱う
        analysis: json_col::<Option<Analysis>>(row, "analysis")?.filter(|a| a.version == analysis::VERSION),
        plan: json_col(row, "plan")?,
        masters: json_col(row, "masters")?,
        rev: row.get("rev")?,
        published_rev: row.get("published_rev")?,
        hidden: row.get("hidden")?,
        en: json_col(row, "en")?,
    })
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Recording>> {
    conn.query_row("SELECT * FROM recordings WHERE id = ?1", [id], recording).optional()
}

/// 録音日の新しい順。
pub fn list(conn: &Connection, status: Option<&str>) -> Result<Vec<Recording>> {
    let mut stmt = conn.prepare(
        "SELECT * FROM recordings WHERE ?1 IS NULL OR status = ?1 ORDER BY recorded_on DESC, created_at DESC",
    )?;
    stmt.query_map([status], recording)?.collect()
}

/// 公開中の録音（一度でも MP3 ができ、公開をやめていないもの）。マスタリングし直している間や、
/// し直しに失敗した後も、前の MP3 で公開を続ける。録音日の新しい順。MP3 は位置がそろってから作るので、
/// 位置は必ずあるが、地図に出せないものは念のため外す。
pub fn list_published(conn: &Connection) -> Result<Vec<Recording>> {
    let mut stmt = conn.prepare(
        "SELECT * FROM recordings WHERE published_rev IS NOT NULL AND hidden = 0
            AND lat IS NOT NULL AND lon IS NOT NULL
         ORDER BY recorded_on DESC, created_at DESC",
    )?;
    stmt.query_map([], recording)?.collect()
}

fn photo(r: &Row) -> Result<Photo> {
    Ok(Photo {
        position: r.get("position")?,
        file: r.get("file")?,
        name: r.get("name")?,
        width: r.get("width")?,
        height: r.get("height")?,
        made: r.get("made")?,
    })
}

pub fn photos(conn: &Connection, id: &str) -> Result<Vec<Photo>> {
    let mut stmt = conn.prepare("SELECT * FROM photos WHERE recording_id = ?1 ORDER BY position")?;
    stmt.query_map([id], photo)?.collect()
}

/// 縮小版の版が made より前の写真（録音の ID と写真）。録音ごとにまとめて、録音日の新しい順
pub fn photos_made_before(conn: &Connection, made: i64) -> Result<Vec<(String, Photo)>> {
    let mut stmt = conn.prepare(
        "SELECT p.* FROM photos p JOIN recordings r ON r.id = p.recording_id WHERE p.made < ?1
         ORDER BY r.recorded_on DESC, r.created_at DESC, p.recording_id, p.position",
    )?;
    stmt.query_map([made], |r| Ok((r.get("recording_id")?, photo(r)?)))?.collect()
}

/// 作り直した縮小版の版と大きさを書く。その写真がもう無ければ false
pub fn set_photo_made(
    conn: &Connection,
    id: &str,
    position: i64,
    made: i64,
    width: i64,
    height: i64,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE photos SET made = ?3, width = ?4, height = ?5 WHERE recording_id = ?1 AND position = ?2",
        params![id, position, made, width, height],
    )?;
    Ok(n == 1)
}

fn to_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

pub fn insert(conn: &mut Connection, rec: &Recording, pics: &[Photo]) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO recordings (id, title, sources, details, tags, note, lat, lon, place, recorded_on,
            audio_file, audio_name, duration, mastering, status, error, created_at, updated_at, en)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            rec.id,
            rec.title,
            to_json(&rec.sources),
            to_json(&rec.details),
            to_json(&rec.tags),
            rec.note,
            rec.lat,
            rec.lon,
            rec.place,
            rec.recorded_on,
            rec.audio_file,
            rec.audio_name,
            rec.duration,
            to_json(&rec.mastering),
            rec.status,
            rec.error,
            rec.created_at,
            rec.updated_at,
            to_json(&rec.en)
        ],
    )?;
    for p in pics {
        insert_photo(&tx, &rec.id, p)?;
    }
    tx.commit()
}

pub fn insert_photo(conn: &Connection, id: &str, p: &Photo) -> Result<()> {
    conn.execute(
        "INSERT INTO photos (recording_id, position, file, name, width, height, made)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![id, p.position, p.file, p.name, p.width, p.height, p.made],
    )?;
    Ok(())
}

/// 画面で直せる項目を書き戻す。remaster のときだけ「処理中」にして rev を上げる（待ちの録音はそのまま。
/// そろったら start_if_ready が回す）。
/// 読んだときの状態を書き戻すと、その間にワーカーが書いた ready や failed を消してしまう。
pub fn save_meta(conn: &Connection, rec: &Recording, remaster: bool) -> Result<()> {
    conn.execute(
        "UPDATE recordings SET title = ?2, sources = ?3, details = ?4, tags = ?5, note = ?6, lat = ?7,
            lon = ?8, place = ?9, recorded_on = ?10, en = ?15,
            status = CASE WHEN ?11 AND status != ?14 THEN ?12 ELSE status END,
            error = CASE WHEN ?11 AND status != ?14 THEN '' ELSE error END,
            rev = CASE WHEN ?11 AND status != ?14 THEN rev + 1 ELSE rev END,
            updated_at = ?13
         WHERE id = ?1",
        params![
            rec.id,
            rec.title,
            to_json(&rec.sources),
            to_json(&rec.details),
            to_json(&rec.tags),
            rec.note,
            rec.lat,
            rec.lon,
            rec.place,
            rec.recorded_on,
            remaster,
            PROCESSING,
            now(),
            WAITING,
            to_json(&rec.en)
        ],
    )?;
    Ok(())
}

/// 音声と位置がそろった「待ち」の録音を、処理中にして rev を上げる。回したら true（呼び手が処理に積む）。
pub fn start_if_ready(conn: &Connection, id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET status = ?2, error = '', rev = rev + 1, updated_at = ?3
         WHERE id = ?1 AND status = ?4 AND audio_file != '' AND lat IS NOT NULL AND lon IS NOT NULL",
        params![id, PROCESSING, now(), WAITING],
    )?;
    Ok(n == 1)
}

/// 音声の無い録音に、原本の音声を付ける。もう付いていたら何もせず false。
pub fn set_audio(conn: &Connection, id: &str, file: &str, name: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET audio_file = ?2, audio_name = ?3, updated_at = ?4 WHERE id = ?1 AND audio_file = ''",
        params![id, file, name, now()],
    )?;
    Ok(n == 1)
}

/// マスタリングをやり直す（処理中にして rev を上げる）。もう処理中か、まだ待ちなら何もせず false。
pub fn requeue(conn: &Connection, id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET status = ?2, error = '', rev = rev + 1, updated_at = ?3
         WHERE id = ?1 AND status NOT IN (?2, ?4)",
        params![id, PROCESSING, now(), WAITING],
    )?;
    Ok(n == 1)
}

/// 今の rev。録音が無ければ None。
pub fn rev(conn: &Connection, id: &str) -> Result<Option<i64>> {
    conn.query_row("SELECT rev FROM recordings WHERE id = ?1", [id], |r| r.get(0)).optional()
}

/// 上書きを保存してマスタリングをやり直す。画面が読んだときの rev（expected_rev）のままのときだけ書き、
/// 書いたら true。その間に別の画面や処理が変えていたら false（古い画面で上書きしないように）。待ちの録音には書かない。
pub fn set_plan(conn: &Connection, id: &str, expected_rev: i64, plan: &Overrides) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET plan = ?3, status = ?4, error = '', rev = rev + 1, updated_at = ?5
         WHERE id = ?1 AND rev = ?2 AND status != ?6",
        params![id, expected_rev, to_json(plan), PROCESSING, now(), WAITING],
    )?;
    Ok(n == 1)
}

/// 仕上げ版を足し、それを使ってやり直す。1 つの文で足すので、2 つ同時に上げても両方残る。
/// 待ちの録音には足さない。
pub fn add_master(conn: &Connection, id: &str, m: &MasterFile) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET masters = json_insert(masters, '$[#]', json(?2)),
            plan = json_set(plan, '$.use_master', json('true')),
            status = ?3, error = '', rev = rev + 1, updated_at = ?4
         WHERE id = ?1 AND status != ?5",
        params![id, to_json(m), PROCESSING, now(), WAITING],
    )?;
    Ok(n == 1)
}

/// 原本の測定を書く。原本は変わらないので、rev にかかわらず書いてよい。
pub fn set_analysis(conn: &Connection, id: &str, a: &Analysis) -> Result<()> {
    conn.execute("UPDATE recordings SET analysis = ?2 WHERE id = ?1", params![id, to_json(a)])?;
    Ok(())
}

/// 処理の結果を書き、公開中にする。まだ処理中で、rev が処理を始めたときのままのときだけ書き、書いたら true。
/// その間にやり直しが積まれていたら何もしない（そちらが書く）。
pub fn set_ready(conn: &Connection, id: &str, rev: i64, duration: f64, mastering: &Value) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET status = ?2, error = '', duration = ?3, mastering = ?4, published_rev = rev,
            updated_at = ?5
         WHERE id = ?1 AND status = ?6 AND rev = ?7",
        params![id, READY, duration, to_json(mastering), now(), PROCESSING, rev],
    )?;
    Ok(n == 1)
}

/// 処理の失敗を書く。条件は set_ready と同じ。公開中なら、前の MP3 で公開を続ける。
pub fn set_failed(conn: &Connection, id: &str, rev: i64, error: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET status = ?2, error = ?3, updated_at = ?4 WHERE id = ?1 AND status = ?5 AND rev = ?6",
        params![id, FAILED, error, now(), PROCESSING, rev],
    )?;
    Ok(n == 1)
}

/// 公開をやめる（true）・公開に戻す（false）。一度でも MP3 ができた録音にだけ書き、書いたら true。
/// まだ公開していない録音は false（音声と位置がそろったら公開する決まりは変えない）。
/// 公開のファイルを移すのは呼び手（同じ書き込みロックの中で移す）。
pub fn set_hidden(conn: &Connection, id: &str, hidden: bool) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET hidden = ?2, updated_at = ?3 WHERE id = ?1 AND published_rev IS NOT NULL",
        params![id, hidden, now()],
    )?;
    Ok(n == 1)
}

/// 写真を 1 枚、登録から外す。その番号の写真が無ければ false
pub fn delete_photo(conn: &Connection, id: &str, position: i64) -> Result<bool> {
    let n =
        conn.execute("DELETE FROM photos WHERE recording_id = ?1 AND position = ?2", params![id, position])?;
    Ok(n == 1)
}

pub fn delete(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM recordings WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// 処理中の録音を 1 件入れた DB（worker のテストも使う）
    pub(crate) fn setup() -> (tempfile::TempDir, Connection, Recording) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sqlite3");
        init(&path).unwrap();
        let mut conn = open(&path).unwrap();
        let rec = Recording {
            id: "20261215-000001".into(),
            title: "t".into(),
            sources: vec!["biophony".into()],
            details: Map::new(),
            tags: vec![],
            note: String::new(),
            lat: Some(1.0),
            lon: Some(2.0),
            place: String::new(),
            recorded_on: "2026-12-15".into(),
            audio_file: "audio.wav".into(),
            audio_name: String::new(),
            duration: None,
            mastering: json!({}),
            status: PROCESSING.into(),
            error: String::new(),
            created_at: 0,
            updated_at: 0,
            analysis: None,
            plan: Overrides::default(),
            masters: vec![],
            rev: 0,
            published_rev: None,
            hidden: false,
            en: Map::new(),
        };
        insert(&mut conn, &rec, &[]).unwrap();
        (dir, conn, rec)
    }

    #[test]
    fn editing_keeps_the_status_the_worker_wrote() {
        let (_dir, conn, mut rec) = setup();
        // 画面が「処理中」の行を読んだ後に、ワーカーが終わった
        let read_while_processing = rec.clone();
        assert!(set_ready(&conn, &rec.id, 0, 8.0, &json!({})).unwrap());
        rec = read_while_processing;
        rec.title = "直した".into();
        rec.en.insert("title".into(), json!("Fixed"));
        save_meta(&conn, &rec, false).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.title.as_str(), now.status.as_str(), now.rev), ("直した", READY, 0));
        assert_eq!(Value::Object(now.en), json!({"title": "Fixed"}));
        // 使う型が変わるときだけ処理中に戻し、rev を上げる
        rec.sources = vec!["radio".into()];
        save_meta(&conn, &rec, true).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.rev), (PROCESSING, 1));
    }

    #[test]
    fn a_result_for_an_old_rev_is_not_written() {
        let (_dir, conn, mut rec) = setup();
        // rev 0 で処理している間に、主な音が変わった（rev 1）
        rec.sources = vec!["radio".into()];
        save_meta(&conn, &rec, true).unwrap();
        assert!(!set_ready(&conn, &rec.id, 0, 8.0, &json!({})).unwrap());
        assert!(!set_failed(&conn, &rec.id, 0, "x").unwrap());
        assert_eq!(get(&conn, &rec.id).unwrap().unwrap().status, PROCESSING);
        // 積み直された処理は書ける。終わった後に同じ処理がもう一度来ても書かない
        assert!(set_ready(&conn, &rec.id, 1, 8.0, &json!({})).unwrap());
        assert!(!set_failed(&conn, &rec.id, 1, "x").unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (READY, Some(1)));
    }

    #[test]
    fn a_published_recording_stays_published_while_remastering() {
        let (_dir, conn, rec) = setup();
        assert!(list_published(&conn).unwrap().is_empty());
        assert!(set_ready(&conn, &rec.id, 0, 8.0, &json!({})).unwrap());
        // やり直し中も、やり直しに失敗した後も、前の MP3 で公開を続ける
        assert!(requeue(&conn, &rec.id).unwrap());
        assert!(!requeue(&conn, &rec.id).unwrap(), "処理中にもう一度積んでも何もしない");
        assert_eq!(list_published(&conn).unwrap().len(), 1);
        assert!(set_failed(&conn, &rec.id, 1, "x").unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (FAILED, Some(0)));
        assert_eq!(list_published(&conn).unwrap().len(), 1);
    }

    #[test]
    fn a_plan_from_a_stale_screen_is_refused() {
        let (_dir, conn, rec) = setup();
        let ov = Overrides { trim_start: Some(1.0), ..Default::default() };
        assert!(set_plan(&conn, &rec.id, 0, &ov).unwrap());
        // rev 0 のときに読んだ画面からは、もう書けない
        assert!(!set_plan(&conn, &rec.id, 0, &Overrides::default()).unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.plan, now.rev, now.status.as_str()), (ov, 1, PROCESSING));
    }

    #[test]
    fn masters_are_appended_and_used() {
        let (_dir, conn, rec) = setup();
        set_plan(&conn, &rec.id, 0, &Overrides { trim_end: Some(2.0), ..Default::default() }).unwrap();
        let m = |n: i64| MasterFile {
            file: format!("master-{n}.wav"),
            name: format!("mine{n}.wav"),
            uploaded_at: n,
        };
        assert!(add_master(&conn, &rec.id, &m(1)).unwrap());
        assert!(add_master(&conn, &rec.id, &m(2)).unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(now.masters, vec![m(1), m(2)]);
        // ほかの上書きは残したまま、仕上げ版を使う
        assert_eq!(now.plan, Overrides { use_master: true, trim_end: Some(2.0), ..Default::default() });
        assert_eq!(now.rev, 3);
        assert!(!add_master(&conn, "20261215-ffffff", &m(3)).unwrap());
    }

    #[test]
    fn analysis_of_another_version_is_ignored() {
        let (_dir, conn, rec) = setup();
        let a = Analysis { version: analysis::VERSION, duration: 8.0, head: vec![0.1], tail: vec![], mid: 0 };
        set_analysis(&conn, &rec.id, &a).unwrap();
        assert_eq!(get(&conn, &rec.id).unwrap().unwrap().analysis, Some(a.clone()));
        let old = Analysis { version: analysis::VERSION + 1, ..a };
        set_analysis(&conn, &rec.id, &old).unwrap();
        assert_eq!(get(&conn, &rec.id).unwrap().unwrap().analysis, None);
    }

    #[test]
    fn a_waiting_recording_starts_once_it_has_audio_and_a_location() {
        let (_dir, mut conn, mut rec) = setup();
        // 写真だけで登録した録音（音声も位置も無い）
        rec.id = "20261215-000002".into();
        (rec.audio_file, rec.lat, rec.lon, rec.status) = (String::new(), None, None, WAITING.into());
        insert(&mut conn, &rec, &[]).unwrap();
        assert!(!start_if_ready(&conn, &rec.id).unwrap());
        // 待ちの間は、やり直しも上書きも仕上げ版も受けない。型が変わる編集でも処理に回さない
        assert!(!requeue(&conn, &rec.id).unwrap());
        assert!(!set_plan(&conn, &rec.id, 0, &Overrides::default()).unwrap());
        let m = MasterFile { file: "master-1.wav".into(), name: String::new(), uploaded_at: 0 };
        assert!(!add_master(&conn, &rec.id, &m).unwrap());
        rec.lat = Some(18.8);
        rec.lon = Some(98.9);
        save_meta(&conn, &rec, true).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.rev, now.lat), (WAITING, 0, Some(18.8)));
        assert!(!start_if_ready(&conn, &rec.id).unwrap(), "音声がまだ無い");
        // 音声は 1 度だけ付く。そろったら処理中にして rev を上げる（2 度目は何もしない）
        assert!(set_audio(&conn, &rec.id, "audio.wav", "261215_0001.WAV").unwrap());
        assert!(!set_audio(&conn, &rec.id, "audio-1.wav", "other.wav").unwrap());
        assert!(start_if_ready(&conn, &rec.id).unwrap());
        assert!(!start_if_ready(&conn, &rec.id).unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!(
            (now.status.as_str(), now.rev, now.audio_file.as_str(), now.audio_name.as_str()),
            (PROCESSING, 1, "audio.wav", "261215_0001.WAV")
        );
        // 待ちのときに読んだ編集でも、書くときに処理が始まっていれば、型の変わる編集はやり直しになる
        rec.sources = vec!["radio".into()];
        save_meta(&conn, &rec, true).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.rev, now.audio_file.as_str()), (PROCESSING, 2, "audio.wav"));
    }

    #[test]
    fn only_recordings_with_a_location_are_listed_as_published() {
        let (_dir, conn, rec) = setup();
        assert!(set_ready(&conn, &rec.id, 0, 8.0, &json!({})).unwrap());
        assert_eq!(list_published(&conn).unwrap().len(), 1);
        conn.execute("UPDATE recordings SET lat = NULL WHERE id = ?1", [&rec.id]).unwrap();
        assert!(list_published(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_hidden_recording_leaves_the_public_list_until_shown_again() {
        let (_dir, conn, rec) = setup();
        // まだ公開していない録音は、公開をやめられない
        assert!(!set_hidden(&conn, &rec.id, true).unwrap());
        assert!(!get(&conn, &rec.id).unwrap().unwrap().hidden);
        assert!(set_ready(&conn, &rec.id, 0, 8.0, &json!({})).unwrap());
        assert!(set_hidden(&conn, &rec.id, true).unwrap());
        assert!(list_published(&conn).unwrap().is_empty());
        // やり直しても、公開をやめたまま
        assert!(requeue(&conn, &rec.id).unwrap());
        assert!(set_ready(&conn, &rec.id, 1, 8.0, &json!({})).unwrap());
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.hidden, now.published_rev), (true, Some(1)));
        assert!(list_published(&conn).unwrap().is_empty());
        assert!(set_hidden(&conn, &rec.id, false).unwrap());
        assert_eq!(list_published(&conn).unwrap().len(), 1);
    }

    #[test]
    fn an_old_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite3");
        // 前の形：位置が必須で、後から足した列が無い
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE recordings (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, genre TEXT NOT NULL,
                    lat REAL NOT NULL, lon REAL NOT NULL, recorded_on TEXT NOT NULL,
                    audio_file TEXT NOT NULL, status TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            )
            .unwrap();
        let err = init(&path).unwrap_err();
        assert!(err.contains("前の形"), "{err}");
        // 今の形は 2 回開いても通る
        let path = dir.path().join("new.sqlite3");
        init(&path).unwrap();
        init(&path).unwrap();
    }

    #[test]
    fn a_column_added_later_is_added_to_an_existing_database() {
        let (dir, mut conn, rec) = setup();
        // 英語・公開をやめる印・縮小版の版の列を足す前の DB（ほかの列は今の形）。写真は前の形で 1 枚ある
        conn.execute_batch(
            "ALTER TABLE recordings DROP COLUMN en; ALTER TABLE recordings DROP COLUMN hidden;
             ALTER TABLE photos DROP COLUMN made",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO photos (recording_id, position, file, name, width, height) VALUES (?1, 0, 'photo-0.jpg', '', 1600, 1200)",
            [&rec.id],
        )
        .unwrap();
        drop(conn);
        let path = dir.path().join("t.sqlite3");
        init(&path).unwrap();
        conn = open(&path).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.title, now.en, now.hidden), (rec.title, Map::new(), false));
        // 前の写真は版 0（ブラウザで縮小した JPEG）で、作り直す対象になる
        let pics = photos(&conn, &rec.id).unwrap();
        assert_eq!((pics.len(), pics[0].made), (1, 0));
        let old = photos_made_before(&conn, 1).unwrap();
        assert_eq!((old.len(), old[0].0.as_str(), old[0].1.position), (1, rec.id.as_str(), 0));
        assert!(set_photo_made(&conn, &rec.id, 0, 1, 1200, 1600).unwrap());
        assert!(photos_made_before(&conn, 1).unwrap().is_empty());
        let pic = &photos(&conn, &rec.id).unwrap()[0];
        assert_eq!((pic.made, pic.width, pic.height), (1, 1200, 1600));
        assert!(!set_photo_made(&conn, &rec.id, 9, 1, 1, 1).unwrap());
    }
}
