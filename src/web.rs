//! Web の窓口。管理画面（/admin、本人だけ）と、公開ディレクトリを出す "/"（FIELDREC_SERVE_PUBLIC）。
//!
//! 本番は 1 つのホスト名で両方を受ける。Cloudflare Access は /admin の下だけにかかるので、
//! /admin の全部をこのアプリでも確かめる（admin_auth）。公開ページはファイルを返すだけ。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tower_http::services::ServeDir;

use crate::auth::{self, Verifier};
use crate::config::Settings;
use crate::db::{self, MasterFile, Photo, Recording};
use crate::genres;
use crate::mastering;
use crate::plan::{self, Overrides};
use crate::publish::{Publisher, audio_rel, photo_rel, remove_public_files};
use crate::records::{self, MetaInput};

/// 1 回のリクエストで受ける大きさ。Cloudflare の上限（100MB）より小さくする
pub const CHUNK_MAX: u64 = 64 * 1024 * 1024;
/// 写真（画面で縮小した JPEG）の上限
const PHOTO_MAX: u64 = 20 * 1024 * 1024;

const ADMIN_HTML: &str = include_str!("../web/admin/index.html");
const ADMIN_JS: &str = include_str!("../web/admin/admin.js");
const ADMIN_CSS: &str = include_str!("../web/admin/admin.css");

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    pub publisher: Arc<Publisher>,
    pub jobs: Sender<String>,
    pub verifier: Option<Arc<dyn Verifier>>,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    eprintln!("内部エラー: {e}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "サーバーで失敗しました".into())
}

fn not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "見つかりません".into())
}

type ApiResult<T> = Result<T, ApiError>;

/// 重い処理（ファイル・DB・ffprobe）をブロッキング用のスレッドで動かす。
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> ApiResult<T> + Send + 'static) -> ApiResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}

// --- 認証 ---

async fn admin_auth(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if st.settings.dev_no_auth {
        return next.run(req).await;
    }
    let Some(verifier) = st.verifier.clone() else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, "管理画面の認証が設定されていません".into())
            .into_response();
    };
    let headers = req.headers();
    let token = headers
        .get(auth::HEADER)
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|c| auth::cookie(c, auth::COOKIE))
        })
        .map(String::from);
    let Some(token) = token else {
        return ApiError(StatusCode::UNAUTHORIZED, "ログインが必要です".into()).into_response();
    };
    match tokio::task::spawn_blocking(move || verifier.verify(&token)).await {
        Ok(Ok(_user)) => next.run(req).await,
        Ok(Err(e)) => {
            eprintln!("Access の JWT が正しくない: {e}");
            ApiError(StatusCode::FORBIDDEN, "ログインが必要です".into()).into_response()
        }
        Err(e) => internal(e).into_response(),
    }
}

// --- 管理画面の HTML ---

fn asset(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

// --- アップロード（分割して受け、途中から続けられる） ---

fn part_path(st: &AppState, uid: &str) -> PathBuf {
    st.settings.uploads_dir.join(format!("{uid}.part"))
}

async fn upload_status(State(st): State<AppState>, UrlPath(uid): UrlPath<String>) -> ApiResult<Json<Value>> {
    if !records::is_upload_id(&uid) {
        return Err(bad("アップロード ID が正しくありません"));
    }
    let size = tokio::fs::metadata(part_path(&st, &uid)).await.map(|m| m.len()).unwrap_or(0);
    Ok(Json(json!({ "size": size })))
}

#[derive(Deserialize)]
struct OffsetQuery {
    offset: u64,
}

async fn upload_chunk(
    State(st): State<AppState>,
    UrlPath(uid): UrlPath<String>,
    Query(q): Query<OffsetQuery>,
    body: Body,
) -> ApiResult<Response> {
    if !records::is_upload_id(&uid) {
        return Err(bad("アップロード ID が正しくありません"));
    }
    let path = part_path(&st, &uid);
    let size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
    if q.offset != size {
        // 前回どこまで届いたかを返す。画面はそこから続ける
        let body = Json(json!({ "size": size, "error": "offset が合いません" }));
        return Ok((StatusCode::CONFLICT, body).into_response());
    }
    // 追記ではなく offset の位置に書く。同じ範囲を送る要求が 2 本重なっても（途切れた要求の本体が
    // 後から届くなど）、同じ位置に同じバイトが入るだけで、2 回分が足されて原本が壊れることはない
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .await
        .map_err(internal)?;
    file.seek(std::io::SeekFrom::Start(size)).await.map_err(internal)?;
    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            // 途中で切れた。届いた分は残し、画面が続きから送り直す
            Err(_) => break,
        };
        written += chunk.len() as u64;
        if written > CHUNK_MAX || size + written > st.settings.max_upload_bytes {
            file.set_len(size).await.map_err(internal)?;
            return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "大きすぎます".into()));
        }
        file.write_all(&chunk).await.map_err(internal)?;
    }
    file.flush().await.map_err(internal)?;
    let now = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(size);
    Ok(Json(json!({ "size": now })).into_response())
}

// --- 録音 ---

#[derive(Deserialize)]
struct UploadRef {
    upload: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct PhotoInput {
    original: UploadRef,
    large: UploadRef,
    small: UploadRef,
    w: i64,
    h: i64,
}

#[derive(Deserialize)]
struct CreateInput {
    #[serde(flatten)]
    meta: MetaInput,
    audio: UploadRef,
    #[serde(default)]
    photos: Vec<PhotoInput>,
}

fn take_upload(st: &AppState, r: &UploadRef, label: &str) -> ApiResult<PathBuf> {
    if !records::is_upload_id(&r.upload) {
        return Err(bad(format!("{label}のアップロードが見つかりません")));
    }
    let p = part_path(st, &r.upload);
    match std::fs::metadata(&p) {
        Ok(m) if m.len() > 0 => Ok(p),
        _ => Err(bad(format!("{label}のアップロードが見つかりません"))),
    }
}

fn is_jpeg(path: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 3];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && b == [0xFF, 0xD8, 0xFF]
}

/// 移す。別のファイルシステムなら写してから消す。
fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst)?;
    std::fs::File::open(dst)?.sync_all()?;
    std::fs::remove_file(src)
}

/// 新しい ID と、その原本のフォルダを作る。ID が既にあれば引き直す。
/// create_dir_all だと既にあるフォルダでも通り、続く rename が既存の原本を上書きしてしまうので、
/// create_dir で「新しく作れた」ことを確かめる。
fn new_folder(st: &AppState, conn: &rusqlite::Connection, recorded_on: &str) -> ApiResult<(String, PathBuf)> {
    for _ in 0..8 {
        let id = records::new_id(recorded_on);
        if claim_folder(&st.settings.originals_dir, conn, &id)? {
            let folder = st.settings.originals_dir.join(&id);
            return Ok((id, folder));
        }
    }
    Err(internal("空いている ID が見つかりません"))
}

/// id の原本のフォルダを新しく作れたら true。DB に同じ ID がある、またはフォルダが既にあれば false。
fn claim_folder(originals: &Path, conn: &rusqlite::Connection, id: &str) -> ApiResult<bool> {
    if db::get(conn, id).map_err(internal)?.is_some() {
        return Ok(false);
    }
    match std::fs::create_dir(originals.join(id)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(internal(e)),
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn create(st: &AppState, input: CreateInput) -> ApiResult<Value> {
    let meta = records::validate_new(&input.meta).map_err(bad)?;
    let audio_part = take_upload(st, &input.audio, "音声")?;
    if input.photos.len() > records::PHOTOS_MAX {
        return Err(bad(format!("写真は {} 枚までです", records::PHOTOS_MAX)));
    }
    let mut photo_parts = Vec::new();
    for p in &input.photos {
        let original = take_upload(st, &p.original, "写真")?;
        let large = take_upload(st, &p.large, "写真")?;
        let small = take_upload(st, &p.small, "写真")?;
        for f in [&large, &small] {
            let len = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            if !is_jpeg(f) || len > PHOTO_MAX {
                return Err(bad(format!("写真の縮小版が JPEG ではありません: {}", p.original.name)));
            }
        }
        if !(1..=10000).contains(&p.w) || !(1..=10000).contains(&p.h) {
            return Err(bad("写真の大きさが正しくありません"));
        }
        photo_parts.push((original, large, small, p));
    }
    mastering::probe(&audio_part).map_err(bad)?;

    let mut conn = db::open(&st.settings.db_path()).map_err(internal)?;
    let (id, folder) = new_folder(st, &conn, &meta.recorded_on)?;
    let audio_file = format!("audio{}", records::safe_ext(&input.audio.name));
    move_file(&audio_part, &folder.join(&audio_file)).map_err(internal)?;
    let mut pics = Vec::new();
    for (i, (original, large, small, p)) in photo_parts.into_iter().enumerate() {
        let position = i as i64;
        let file = format!("photo-{i}{}", records::safe_ext(&p.original.name));
        move_file(&original, &folder.join(&file)).map_err(internal)?;
        move_file(&large, &st.settings.public_dir.join(photo_rel(&id, position, false))).map_err(internal)?;
        move_file(&small, &st.settings.public_dir.join(photo_rel(&id, position, true))).map_err(internal)?;
        pics.push(Photo { position, file, name: clip(&p.original.name, 200), width: p.w, height: p.h });
    }
    let now = db::now();
    let rec = Recording {
        id: id.clone(),
        title: meta.title,
        genre: meta.genre,
        details: meta.details,
        tags: meta.tags,
        note: meta.note,
        lat: meta.lat,
        lon: meta.lon,
        place: meta.place,
        recorded_on: meta.recorded_on,
        audio_file,
        audio_name: clip(&input.audio.name, 200),
        duration: None,
        mastering: json!({}),
        status: db::PROCESSING.into(),
        error: String::new(),
        created_at: now,
        updated_at: now,
        analysis: None,
        plan: Default::default(),
        masters: vec![],
        rev: 0,
        published_rev: None,
    };
    db::insert(&mut conn, &rec, &pics).map_err(internal)?;
    records::write_meta_json(&folder, &rec, &pics).map_err(internal)?;
    let _ = st.jobs.send(id.clone());
    Ok(json!({ "id": id }))
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| bad(format!("JSON が読めません: {e}")))
}

async fn create_recording(State(st): State<AppState>, body: axum::body::Bytes) -> ApiResult<Response> {
    let input: CreateInput = parse_json(&body)?;
    let out = blocking(move || create(&st, input)).await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

/// 管理画面に返す形。公開ファイルは /admin/preview/ から見られる。
/// mastering は公開中の MP3 を作ったときの受領書（やり直し中なら前のもの）。
fn admin_view(rec: &Recording, pics: &[Photo]) -> Value {
    let preset = genres::get(&rec.genre).map(|g| g.preset);
    json!({
        "id": rec.id, "title": rec.title, "genre": rec.genre, "details": rec.details,
        "tags": rec.tags, "note": rec.note, "lat": rec.lat, "lon": rec.lon, "place": rec.place,
        "recorded_on": rec.recorded_on, "status": rec.status, "error": rec.error,
        "duration": rec.duration, "audio_name": rec.audio_name,
        "rev": rec.rev,
        "published": rec.published_rev.is_some(),
        "gain_db": rec.mastering.get("gain_db"),
        "mastering": rec.mastering,
        "plan": rec.plan,
        "defaults": preset.map(|p| json!({"target_lufs": p.target_lufs, "max_limit_db": p.max_limit_db})),
        // 作り直すと同じ名前のファイルが置き換わるので、rev を付けて前のものを聴かないようにする
        "preview_audio": rec.published_rev.map(|r| format!("preview/{}?v={r}", audio_rel(&rec.id))),
        // ダウンロード（/admin/originals/ は原本のフォルダ）
        "original": format!("originals/{}/{}", rec.id, rec.audio_file),
        "masters": rec.masters.iter().map(|m| json!({
            "file": m.file, "name": m.name, "uploaded_at": m.uploaded_at,
            "url": format!("originals/{}/{}", rec.id, m.file),
        })).collect::<Vec<_>>(),
        "photos": pics.iter().map(|p| json!({
            "position": p.position,
            "name": p.name,
            "thumb": format!("preview/{}", photo_rel(&rec.id, p.position, true)),
        })).collect::<Vec<_>>(),
    })
}

async fn list_recordings(State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let out = blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let recs = db::list(&conn, None).map_err(internal)?;
        let mut items = Vec::with_capacity(recs.len());
        for r in &recs {
            items.push(admin_view(r, &db::photos(&conn, &r.id).map_err(internal)?));
        }
        Ok(Value::Array(items))
    })
    .await?;
    Ok(Json(out))
}

async fn update_recording(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: MetaInput = parse_json(&body)?;
    let out = blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let mut rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let remaster = records::apply_patch(&mut rec, &input).map_err(bad)?;
        // 状態は読んだ値を書き戻さない（その間にワーカーが書いた ready や failed を消さないように）
        db::save_meta(&conn, &rec, remaster).map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&st.settings.originals_dir.join(&id), &rec, &pics).map_err(internal)?;
        if remaster {
            let _ = st.jobs.send(id.clone());
        }
        // ジャンルを変えてマスタリングし直す間も、前の MP3 で公開を続ける
        st.publisher.rebuild();
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

async fn delete_recording(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult<StatusCode> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let positions: Vec<i64> =
            db::photos(&conn, &id).map_err(internal)?.iter().map(|p| p.position).collect();
        db::delete(&conn, &id).map_err(internal)?;
        drop(conn);
        remove_public_files(&st.settings, &id, &positions);
        // 原本は消さず、_deleted に移す（取り直せないので）
        let src = st.settings.originals_dir.join(&id);
        if src.exists() {
            let trash = st.settings.originals_dir.join("_deleted");
            std::fs::create_dir_all(&trash).map_err(internal)?;
            std::fs::rename(&src, trash.join(format!("{id}-{}", db::now()))).map_err(internal)?;
        }
        st.publisher.rebuild();
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PlanInput {
    /// 画面が読んだときの rev。その後に変わっていたら断る
    rev: i64,
    plan: Overrides,
}

/// 上書きを保存して、マスタリングをやり直す。
async fn put_plan(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: PlanInput = parse_json(&body)?;
    input.plan.validate().map_err(bad)?;
    let out = blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        if input.plan.use_master && rec.masters.is_empty() {
            return Err(bad("自分のマスターがまだありません"));
        }
        // 原本の長さが分かっていれば、切る長さをここで確かめる（分かっていなければ処理のときに確かめる）
        if let (Some(a), Some(g)) = (&rec.analysis, genres::get(&rec.genre)) {
            plan::decide(&g.preset, a.duration, &input.plan).map_err(bad)?;
        }
        if !db::set_plan(&conn, &id, input.rev, &input.plan).map_err(internal)? {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "ほかの画面か処理で変わっていました。「直す」を押し直してから保存してください".into(),
            ));
        }
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&st.settings.originals_dir.join(&id), &rec, &pics).map_err(internal)?;
        let _ = st.jobs.send(id.clone());
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

/// 自分のマスターの名前を、既にあるファイルを上書きせずに押さえる（空のファイルを create_new で作る）。
/// 番号は拡張子にかかわらず、今ある master-<n> の次から。
fn claim_master(folder: &Path, ext: &str) -> std::io::Result<(String, PathBuf)> {
    let last = std::fs::read_dir(folder)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let rest = name.strip_prefix("master-")?;
            rest.split('.').next()?.parse::<u32>().ok()
        })
        .max()
        .unwrap_or(0);
    for n in last + 1..last + 10000 {
        let file = format!("master-{n}{ext}");
        let path = folder.join(&file);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("空いている名前がありません"))
}

/// src を、claim_master で押さえた空のファイル dst に移す。置き換えるのは自分で作った空のファイルだけ。
/// 別のファイルシステムなら、押さえたファイルに写してから src を消す。
fn move_into_claimed(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let mut out = std::fs::OpenOptions::new().write(true).truncate(true).open(dst)?;
    std::io::copy(&mut std::fs::File::open(src)?, &mut out)?;
    out.sync_all()?;
    std::fs::remove_file(src)
}

/// 自分で仕上げたマスターを足し、公開の MP3 をそれで作り直す（音には手を入れない）。
/// 前に上げたマスターも原本も、そのまま残す。
async fn upload_master(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: UploadRef = parse_json(&body)?;
    let out = blocking(move || {
        let part = take_upload(&st, &input, "マスター")?;
        mastering::probe(&part).map_err(bad)?;
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let folder = st.settings.originals_dir.join(&id);
        let (file, path) = claim_master(&folder, &records::safe_ext(&input.name)).map_err(internal)?;
        if let Err(e) = move_into_claimed(&part, &path) {
            // 押さえただけの空のファイル（原本ではない）を片付ける
            let _ = std::fs::remove_file(&path);
            return Err(internal(e));
        }
        let m = MasterFile { file, name: clip(&input.name, 200), uploaded_at: db::now() };
        if !db::add_master(&conn, &id, &m).map_err(internal)? {
            return Err(not_found());
        }
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&folder, &rec, &pics).map_err(internal)?;
        let _ = st.jobs.send(id.clone());
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

async fn retry_recording(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult<StatusCode> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        // もう処理中なら積まない（同じ処理を 2 回しない）
        if db::requeue(&conn, &id).map_err(internal)? {
            let _ = st.jobs.send(id);
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::ACCEPTED)
}

/// 管理画面の応答はすべて、ブラウザにも Cloudflare にも残させない。/admin/preview の MP3 は
/// 作り直すと同じ名前で中身が変わり、Cloudflare は .mp3 を既定でキャッシュする。
async fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("private, no-store"));
    res
}

/// 原本のフォルダから出すものは、ブラウザで開かずに保存させる。
async fn attachment(mut res: Response) -> Response {
    if res.status().is_success() {
        res.headers_mut().insert(header::CONTENT_DISPOSITION, header::HeaderValue::from_static("attachment"));
    }
    res
}

pub fn router(state: AppState) -> Router {
    // ディレクトリへの転送は /admin/preview などの前置きを落とすので、しない
    let preview = ServeDir::new(&state.settings.public_dir).append_index_html_on_directories(false);
    // 原本・自分のマスターのダウンロード（Range で途中から続けられる）。ファイル名は画面のリンクで付ける
    let originals: Router = Router::new()
        .fallback_service(
            ServeDir::new(&state.settings.originals_dir).append_index_html_on_directories(false),
        )
        .layer(middleware::map_response(attachment));
    let admin = Router::new()
        .route("/admin", get(|| async { Redirect::permanent("/admin/") }))
        .route("/admin/", get(|| async { asset("text/html; charset=utf-8", ADMIN_HTML) }))
        .route("/admin/admin.js", get(|| async { asset("text/javascript; charset=utf-8", ADMIN_JS) }))
        .route("/admin/admin.css", get(|| async { asset("text/css; charset=utf-8", ADMIN_CSS) }))
        .route("/admin/api/genres", get(|| async { Json(genres::definitions()) }))
        .route(
            "/admin/api/uploads/{uid}",
            get(upload_status).put(upload_chunk).layer(DefaultBodyLimit::disable()),
        )
        .route("/admin/api/recordings", get(list_recordings).post(create_recording))
        .route("/admin/api/recordings/{id}", axum::routing::patch(update_recording).delete(delete_recording))
        .route("/admin/api/recordings/{id}/retry", axum::routing::post(retry_recording))
        .route("/admin/api/recordings/{id}/plan", axum::routing::put(put_plan))
        .route("/admin/api/recordings/{id}/masters", axum::routing::post(upload_master))
        .nest_service("/admin/preview", preview)
        .nest_service("/admin/originals", originals)
        .route_layer(middleware::map_response(no_store))
        .route_layer(middleware::from_fn_with_state(state.clone(), admin_auth));
    // 外からの見張り用（認証なし。中身を何も返さない）
    let mut app = admin.route("/healthz", get(|| async { "ok" })).with_state(state.clone());
    if state.settings.serve_public {
        app = app.fallback_service(ServeDir::new(&state.settings.public_dir));
    }
    app
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_master_never_takes_an_existing_name() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        std::fs::write(folder.join("audio.wav"), b"original").unwrap();
        assert_eq!(claim_master(folder, ".wav").unwrap().0, "master-1.wav");
        // 番号は拡張子をまたいで続く。押さえたファイルは空で、既にあるファイルには触らない
        let (name, path) = claim_master(folder, ".mp3").unwrap();
        assert_eq!((name.as_str(), std::fs::read(&path).unwrap().len()), ("master-2.mp3", 0));
        std::fs::write(folder.join("master-7.flac"), b"mine").unwrap();
        assert_eq!(claim_master(folder, "").unwrap().0, "master-8");
        assert_eq!(std::fs::read(folder.join("master-7.flac")).unwrap(), b"mine");
        // 押さえた空のファイルへ移す
        let src = dir.path().join("upload.part");
        std::fs::write(&src, b"new master").unwrap();
        move_into_claimed(&src, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new master");
        assert!(!src.exists());
    }

    #[test]
    fn an_id_already_in_use_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.sqlite3");
        db::init(&db_path).unwrap();
        let conn = db::open(&db_path).unwrap();
        let originals = dir.path().join("originals");
        std::fs::create_dir(&originals).unwrap();

        // 既にある原本のフォルダは使わず、中身にも触らない
        let taken = originals.join("20261215-aaaaaa");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("audio.wav"), b"original").unwrap();
        assert!(matches!(claim_folder(&originals, &conn, "20261215-aaaaaa"), Ok(false)));
        assert_eq!(std::fs::read(taken.join("audio.wav")).unwrap(), b"original");

        // DB に行がある ID も使わない（フォルダが無くても）
        conn.execute(
            "INSERT INTO recordings (id, title, genre, lat, lon, recorded_on, audio_file, status, created_at, updated_at)
             VALUES ('20261215-bbbbbb', 't', 'nature', 0, 0, '2026-12-15', 'audio.wav', 'ready', 0, 0)",
            [],
        )
        .unwrap();
        assert!(matches!(claim_folder(&originals, &conn, "20261215-bbbbbb"), Ok(false)));
        assert!(!originals.join("20261215-bbbbbb").exists());

        // 空いている ID はフォルダを作って使う
        assert!(matches!(claim_folder(&originals, &conn, "20261215-cccccc"), Ok(true)));
        assert!(originals.join("20261215-cccccc").is_dir());
    }
}
