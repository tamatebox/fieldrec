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
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    genre       TEXT NOT NULL,
    details     TEXT NOT NULL DEFAULT '{}',
    tags        TEXT NOT NULL DEFAULT '[]',
    note        TEXT NOT NULL DEFAULT '',
    lat         REAL NOT NULL,
    lon         REAL NOT NULL,
    place       TEXT NOT NULL DEFAULT '',
    recorded_on TEXT NOT NULL,
    audio_file  TEXT NOT NULL,
    audio_name  TEXT NOT NULL DEFAULT '',
    duration    REAL,
    mastering   TEXT NOT NULL DEFAULT '{}',
    status      TEXT NOT NULL,
    error       TEXT NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS photos (
    recording_id TEXT NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    file         TEXT NOT NULL,
    name         TEXT NOT NULL DEFAULT '',
    width        INTEGER NOT NULL,
    height       INTEGER NOT NULL,
    PRIMARY KEY (recording_id, position)
);
";

/// 後から足した列。古い DB には init で足す
const ADDED_COLUMNS: &[(&str, &str)] = &[
    // 原本の測定（analysis.rs）。原本は変わらないので使い回す
    ("analysis", "TEXT NOT NULL DEFAULT '{}'"),
    // 管理画面での上書き（plan.rs の Overrides）
    ("plan", "TEXT NOT NULL DEFAULT '{}'"),
    // 上げた自分のマスター（MasterFile の並び、古い順）
    ("masters", "TEXT NOT NULL DEFAULT '[]'"),
    // やり直しの世代
    ("rev", "INTEGER NOT NULL DEFAULT 0"),
    // 公開中の MP3 を作った rev。NULL ならまだ公開していない
    ("published_rev", "INTEGER"),
];

pub const PROCESSING: &str = "processing";
pub const READY: &str = "ready";
pub const FAILED: &str = "failed";

#[derive(Debug, Clone, Serialize)]
pub struct Recording {
    pub id: String,
    pub title: String,
    pub genre: String,
    pub details: Map<String, Value>,
    pub tags: Vec<String>,
    pub note: String,
    pub lat: f64,
    pub lon: f64,
    pub place: String,
    pub recorded_on: String,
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
}

/// 自分で仕上げて上げたマスター。原本のフォルダに master-<n>.<拡張子> で置き、消さない。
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
    pub file: String,
    pub name: String,
    pub width: i64,
    pub height: i64,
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

pub fn init(path: &Path) -> Result<()> {
    let conn = open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.execute_batch(SCHEMA)?;
    let have: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('recordings')")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_>>()?;
    for (name, decl) in ADDED_COLUMNS {
        if !have.iter().any(|h| h == name) {
            conn.execute_batch(&format!("ALTER TABLE recordings ADD COLUMN {name} {decl}"))?;
            if *name == "published_rev" {
                // 前からある録音は、処理が終わっていれば公開中
                conn.execute("UPDATE recordings SET published_rev = rev WHERE status = ?1", [READY])?;
            }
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
        genre: row.get("genre")?,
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

/// 公開中の録音（一度でも MP3 ができたもの）。マスタリングし直している間や、し直しに失敗した後も、
/// 前の MP3 で公開を続ける。録音日の新しい順。
pub fn list_published(conn: &Connection) -> Result<Vec<Recording>> {
    let mut stmt = conn.prepare(
        "SELECT * FROM recordings WHERE published_rev IS NOT NULL ORDER BY recorded_on DESC, created_at DESC",
    )?;
    stmt.query_map([], recording)?.collect()
}

pub fn photos(conn: &Connection, id: &str) -> Result<Vec<Photo>> {
    let mut stmt = conn.prepare(
        "SELECT position, file, name, width, height FROM photos WHERE recording_id = ?1 ORDER BY position",
    )?;
    stmt.query_map([id], |r| {
        Ok(Photo {
            position: r.get(0)?,
            file: r.get(1)?,
            name: r.get(2)?,
            width: r.get(3)?,
            height: r.get(4)?,
        })
    })?
    .collect()
}

fn to_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

pub fn insert(conn: &mut Connection, rec: &Recording, pics: &[Photo]) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO recordings (id, title, genre, details, tags, note, lat, lon, place, recorded_on,
            audio_file, audio_name, duration, mastering, status, error, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            rec.id,
            rec.title,
            rec.genre,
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
            rec.updated_at
        ],
    )?;
    for p in pics {
        tx.execute(
            "INSERT INTO photos (recording_id, position, file, name, width, height) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![rec.id, p.position, p.file, p.name, p.width, p.height],
        )?;
    }
    tx.commit()
}

/// 画面で直せる項目を書き戻す。remaster のときだけ「処理中」にして rev を上げる。
/// 読んだときの状態を書き戻すと、その間にワーカーが書いた ready や failed を消してしまう。
pub fn save_meta(conn: &Connection, rec: &Recording, remaster: bool) -> Result<()> {
    conn.execute(
        "UPDATE recordings SET title = ?2, genre = ?3, details = ?4, tags = ?5, note = ?6, lat = ?7,
            lon = ?8, place = ?9, recorded_on = ?10,
            status = CASE WHEN ?11 THEN ?12 ELSE status END,
            error = CASE WHEN ?11 THEN '' ELSE error END,
            rev = CASE WHEN ?11 THEN rev + 1 ELSE rev END,
            updated_at = ?13
         WHERE id = ?1",
        params![
            rec.id,
            rec.title,
            rec.genre,
            to_json(&rec.details),
            to_json(&rec.tags),
            rec.note,
            rec.lat,
            rec.lon,
            rec.place,
            rec.recorded_on,
            remaster,
            PROCESSING,
            now()
        ],
    )?;
    Ok(())
}

/// マスタリングをやり直す（処理中にして rev を上げる）。もう処理中なら何もせず false。
pub fn requeue(conn: &Connection, id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET status = ?2, error = '', rev = rev + 1, updated_at = ?3 WHERE id = ?1 AND status != ?2",
        params![id, PROCESSING, now()],
    )?;
    Ok(n == 1)
}

/// 今の rev。録音が無ければ None。
pub fn rev(conn: &Connection, id: &str) -> Result<Option<i64>> {
    conn.query_row("SELECT rev FROM recordings WHERE id = ?1", [id], |r| r.get(0)).optional()
}

/// 上書きを保存してマスタリングをやり直す。画面が読んだときの rev（expected_rev）のままのときだけ書き、
/// 書いたら true。その間に別の画面や処理が変えていたら false（古い画面で上書きしないように）。
pub fn set_plan(conn: &Connection, id: &str, expected_rev: i64, plan: &Overrides) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET plan = ?3, status = ?4, error = '', rev = rev + 1, updated_at = ?5
         WHERE id = ?1 AND rev = ?2",
        params![id, expected_rev, to_json(plan), PROCESSING, now()],
    )?;
    Ok(n == 1)
}

/// 自分のマスターを足し、それを使ってやり直す。1 つの文で足すので、2 つ同時に上げても両方残る。
pub fn add_master(conn: &Connection, id: &str, m: &MasterFile) -> Result<bool> {
    let n = conn.execute(
        "UPDATE recordings SET masters = json_insert(masters, '$[#]', json(?2)),
            plan = json_set(plan, '$.use_master', json('true')),
            status = ?3, error = '', rev = rev + 1, updated_at = ?4
         WHERE id = ?1",
        params![id, to_json(m), PROCESSING, now()],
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
            genre: "nature".into(),
            details: Map::new(),
            tags: vec![],
            note: String::new(),
            lat: 1.0,
            lon: 2.0,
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
        save_meta(&conn, &rec, false).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.title.as_str(), now.status.as_str(), now.rev), ("直した", READY, 0));
        // ジャンルを変えたときだけ処理中に戻し、rev を上げる
        rec.genre = "music".into();
        save_meta(&conn, &rec, true).unwrap();
        let now = get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.rev), (PROCESSING, 1));
    }

    #[test]
    fn a_result_for_an_old_rev_is_not_written() {
        let (_dir, conn, mut rec) = setup();
        // rev 0 で処理している間に、ジャンルが変わった（rev 1）
        rec.genre = "music".into();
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
        // ほかの上書きは残したまま、マスターを使う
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
    fn an_old_database_gets_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite3");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO recordings (id, title, genre, lat, lon, recorded_on, audio_file, status, created_at, updated_at)
             VALUES ('20261215-000001', 't', 'nature', 0, 0, '2026-12-15', 'audio.wav', 'ready', 0, 0),
                    ('20261215-000002', 't', 'nature', 0, 0, '2026-12-15', 'audio.wav', 'failed', 0, 0)",
            [],
        )
        .unwrap();
        drop(conn);
        init(&path).unwrap();
        init(&path).unwrap(); // 2 回目は何もしない
        let conn = open(&path).unwrap();
        let ready = get(&conn, "20261215-000001").unwrap().unwrap();
        assert_eq!((ready.rev, ready.published_rev, ready.plan), (0, Some(0), Overrides::default()));
        assert_eq!(get(&conn, "20261215-000002").unwrap().unwrap().published_rev, None);
    }
}
