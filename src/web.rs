//! Web の窓口。管理画面（/admin、本人だけ）と、公開ディレクトリを出す "/"（FIELDREC_SERVE_PUBLIC）。
//!
//! 本番は 1 つのホスト名で両方を受ける。Cloudflare Access は /admin の下だけにかかるので、
//! /admin の全部をこのアプリでも確かめる（admin_auth）。公開ページはファイルを返すだけ。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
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
use crate::mastering;
use crate::photos;
use crate::plan::{self, Overrides};
use crate::profiles;
use crate::publish::{
    Publisher, audio_rel, files_dir, move_files, photo_rel, remove_public_files, remove_public_photo,
    unlisted_dir,
};
use crate::records::{self, MetaInput};
use crate::sources;

/// 1 回のリクエストで受ける大きさ。Cloudflare の上限（100MB）より小さくする
pub const CHUNK_MAX: u64 = 64 * 1024 * 1024;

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

fn conflict(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::CONFLICT, msg.into())
}

/// 音声か位置がまだ無い録音には、マスタリングの操作をさせない
fn refuse_waiting(rec: &Recording) -> ApiResult<()> {
    if rec.status == db::WAITING {
        return Err(bad("音声と位置がそろうまで、マスタリングはできません"));
    }
    Ok(())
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
    match check_access(&st, req.headers()).await {
        Ok(()) => next.run(req).await,
        // 断るときは本体（アップロードの分割など）を読まないので、接続を閉じると知らせる
        Err(e) => closing(e.into_response()),
    }
}

async fn check_access(st: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    let Some(verifier) = st.verifier.clone() else {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "管理画面の認証が設定されていません".into()));
    };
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
        return Err(ApiError(StatusCode::UNAUTHORIZED, "ログインが必要です".into()));
    };
    match tokio::task::spawn_blocking(move || verifier.verify(&token)).await {
        Ok(Ok(_user)) => Ok(()),
        Ok(Err(e)) => {
            eprintln!("Access の JWT が正しくない: {e}");
            Err(ApiError(StatusCode::FORBIDDEN, "ログインが必要です".into()))
        }
        Err(e) => Err(internal(e)),
    }
}

/// 応答に `Connection: close` を付ける。本体を読み終えずに返す応答に使う。読み残しがまだ届いて
/// いなければ、hyper は応答を送った後でこの接続を閉じる。閉じると知らせないと、相手（cloudflared や
/// 手元から直につないだクライアント）が同じ接続に次の要求を送り、その要求が切れる
fn closing(mut res: Response) -> Response {
    res.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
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
) -> Response {
    let res = receive_chunk(st, uid, q, body).await.into_response();
    // 失敗のときは本体を読み終えずに返すことがある（offset が合わない 409 など）ので、いつも接続を閉じる
    if res.status().is_success() { res } else { closing(res) }
}

async fn receive_chunk(st: AppState, uid: String, q: OffsetQuery, body: Body) -> ApiResult<Response> {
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

/// 写真 1 枚：原本のアップロード。縮小版はサーバーが原本から作る（photos::make）
#[derive(Deserialize)]
struct PhotoInput {
    original: UploadRef,
}

/// 作成。音声と写真は、どちらか一方だけでもよい（もう一方は後から足す）
#[derive(Deserialize)]
struct CreateInput {
    #[serde(flatten)]
    meta: MetaInput,
    #[serde(default)]
    audio: Option<UploadRef>,
    #[serde(default)]
    photos: Vec<PhotoInput>,
}

/// 写真を足す
#[derive(Deserialize)]
struct PhotosInput {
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

/// 受け取った写真 1 枚分：原本のアップロードと、そこから作った縮小版（アップロードの置き場所に作る）。
/// 縮小版を公開の場所へ移さないまま終わったら（途中で断ったときなど）、捨てる
struct PhotoParts<'a> {
    original: PathBuf,
    large: PathBuf,
    small: PathBuf,
    size: photos::Size,
    input: &'a PhotoInput,
}

impl Drop for PhotoParts<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.large);
        let _ = std::fs::remove_file(&self.small);
    }
}

/// 写真の原本のアップロードから縮小版を作る。写真として読めなければ断る。
/// 1 枚ずつ作る（同時に展開するのは 1 枚だけ。photos::make）ので、DB のロックの外で呼ぶ
fn make_photos<'a>(st: &AppState, input: &'a [PhotoInput]) -> ApiResult<Vec<PhotoParts<'a>>> {
    let mut out = Vec::new();
    for p in input {
        let original = take_upload(st, &p.original, "写真")?;
        let made = |ext: &str| {
            let mut name = original.as_os_str().to_owned();
            name.push(ext);
            PathBuf::from(name)
        };
        let (large, small) = (made(".large.webp"), made(".small.webp"));
        let size = photos::make(&original, &large, &small)
            .map_err(|e| bad(format!("写真を読めません: {}（{e}）", p.original.name)))?;
        out.push(PhotoParts { original, large, small, size, input: p });
    }
    Ok(out)
}

fn too_many_photos() -> ApiError {
    bad(format!("写真は {} 枚までです", records::PHOTOS_MAX))
}

fn create(st: &AppState, input: CreateInput) -> ApiResult<Value> {
    let meta = records::validate_new(&input.meta).map_err(bad)?;
    let audio_part = input.audio.as_ref().map(|a| take_upload(st, a, "音声")).transpose()?;
    if audio_part.is_none() && input.photos.is_empty() {
        return Err(bad("音声ファイルか写真を選んでください"));
    }
    if input.photos.len() > records::PHOTOS_MAX {
        return Err(too_many_photos());
    }
    let photo_parts = make_photos(st, &input.photos)?;
    if let Some(part) = &audio_part {
        mastering::probe(part).map_err(bad)?;
    }

    let mut conn = db::open(&st.settings.db_path()).map_err(internal)?;
    let (id, folder) = new_folder(st, &conn, &meta.recorded_on)?;
    // 新しく作ったフォルダなので、同じ名前のファイルは無い
    let (audio_file, audio_name) = match (&input.audio, &audio_part) {
        (Some(a), Some(part)) => {
            let file = format!("audio{}", records::safe_ext(&a.name));
            move_file(part, &folder.join(&file)).map_err(internal)?;
            (file, clip(&a.name, 200))
        }
        _ => (String::new(), String::new()),
    };
    let mut pics = Vec::new();
    for (i, parts) in photo_parts.into_iter().enumerate() {
        let position = i as i64;
        let p = parts.input;
        let file = format!("photo-{i}{}", records::safe_ext(&p.original.name));
        move_file(&parts.original, &folder.join(&file)).map_err(internal)?;
        move_public_photo(st, &id, position, &parts, false)?;
        pics.push(photo_of(position, file, &parts));
    }
    let now = db::now();
    // 音声と位置がそろっていれば、すぐに処理する。足りなければ、そろうまで待つ
    let ready = !audio_file.is_empty() && meta.lat.is_some() && meta.lon.is_some();
    let rec = Recording {
        id: id.clone(),
        title: meta.title,
        sources: meta.sources,
        details: meta.details,
        tags: meta.tags,
        note: meta.note,
        lat: meta.lat,
        lon: meta.lon,
        place: meta.place,
        recorded_on: meta.recorded_on,
        audio_file,
        audio_name,
        duration: None,
        mastering: json!({}),
        status: (if ready { db::PROCESSING } else { db::WAITING }).into(),
        error: String::new(),
        created_at: now,
        updated_at: now,
        analysis: None,
        plan: Default::default(),
        masters: vec![],
        rev: 0,
        published_rev: None,
        hidden: false,
        en: meta.en,
    };
    db::insert(&mut conn, &rec, &pics).map_err(internal)?;
    records::write_meta_json(&folder, &rec, &pics).map_err(internal)?;
    if ready {
        let _ = st.jobs.send(id.clone());
    }
    Ok(admin_view(&rec, &pics))
}

/// 写真の縮小版 2 つを公開ディレクトリ（公開をやめた録音なら unlisted_dir）に置く
/// （原本ではないので、前のものがあれば置き換わる）。
fn move_public_photo(
    st: &AppState,
    id: &str,
    position: i64,
    parts: &PhotoParts,
    hidden: bool,
) -> ApiResult<()> {
    let dir = files_dir(&st.settings, hidden);
    move_file(&parts.large, &dir.join(photo_rel(id, position, false, photos::VERSION))).map_err(internal)?;
    move_file(&parts.small, &dir.join(photo_rel(id, position, true, photos::VERSION))).map_err(internal)
}

/// 登録する写真（原本のファイル名 file と、作った縮小版の大きさ）
fn photo_of(position: i64, file: String, parts: &PhotoParts) -> Photo {
    Photo {
        position,
        file,
        name: clip(&parts.input.original.name, 200),
        width: parts.size.width,
        height: parts.size.height,
        made: photos::VERSION,
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| bad(format!("JSON が読めません: {e}")))
}

async fn create_recording(State(st): State<AppState>, body: axum::body::Bytes) -> ApiResult<Response> {
    let input: CreateInput = parse_json(&body)?;
    let out = blocking(move || create(&st, input)).await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

/// 管理画面に返す形。公開ファイルは /admin/preview/ から見られる（公開をやめたものも）。
/// published は一度でも MP3 ができたか、hidden は公開をやめたか（公開ページに出るのは published で hidden でないもの）。
/// mastering は公開中の MP3 を作ったときの受領書（やり直し中なら前のもの）。
/// recommended は保存した分類と種類から決めたおすすめの型（plan.profile が無ければ、これで作る）。
/// suggestion は原本の測定から出した、頭と終わりを切る候補。使う型が操作音を探すときだけ出し、
/// 画面は「編集」の切る長さの欄に入れておく（保存するまでは使わない）。
/// en は英語のページに出す文（records::validate_en）。
fn admin_view(rec: &Recording, pics: &[Photo]) -> Value {
    json!({
        "id": rec.id, "title": rec.title, "sources": rec.sources, "details": rec.details,
        "tags": rec.tags, "note": rec.note, "lat": rec.lat, "lon": rec.lon, "place": rec.place,
        "en": rec.en,
        // waiting は音声か位置がまだ無い（original と lat が null かで、どちらかが分かる）
        "recorded_on": rec.recorded_on, "status": rec.status, "error": rec.error,
        "duration": rec.duration, "audio_name": rec.audio_name,
        "rev": rec.rev,
        "published": rec.published_rev.is_some(),
        "hidden": rec.hidden,
        "gain_db": rec.mastering.get("gain_db"),
        "mastering": rec.mastering,
        "plan": rec.plan,
        "recommended": profiles::recommend(&rec.sources, &rec.details).key,
        "suggestion": rec.analysis.as_ref()
            .filter(|_| records::profile_in_use(rec).preset.find_handling_noise)
            .and_then(plan::suggest),
        // 作り直すと同じ名前のファイルが置き換わるので、rev を付けて前のものを聴かないようにする
        "preview_audio": rec.published_rev.map(|r| format!("preview/{}?v={r}", audio_rel(&rec.id))),
        // ダウンロード（/admin/originals/ は原本のフォルダ）。音声がまだ無ければ null
        "original": rec.has_audio().then(|| format!("originals/{}/{}", rec.id, rec.audio_file)),
        "masters": rec.masters.iter().map(|m| json!({
            "file": m.file, "name": m.name, "uploaded_at": m.uploaded_at,
            "url": format!("originals/{}/{}", rec.id, m.file),
        })).collect::<Vec<_>>(),
        "photos": pics.iter().map(|p| json!({
            "position": p.position,
            "name": p.name,
            "thumb": format!("preview/{}", photo_rel(&rec.id, p.position, true, p.made)),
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
        // 使う型が変わるならやり直す。待ちの録音は save_meta が待ちのままにする（積んでも処理は何もしない）。
        // 読んだときは待ちでも、書くまでに音声が付いて処理が始まっていれば、やり直しになる
        let remaster = records::apply_patch(&mut rec, &input).map_err(bad)?;
        // 状態は読んだ値を書き戻さない（その間にワーカーが書いた ready や failed を消さないように）
        db::save_meta(&conn, &rec, remaster).map_err(internal)?;
        // 位置を足して音声とそろったら、処理に回す
        let started = db::start_if_ready(&conn, &id).map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&st.settings.originals_dir.join(&id), &rec, &pics).map_err(internal)?;
        if remaster || started {
            let _ = st.jobs.send(id.clone());
        }
        // 使う型が変わってマスタリングし直す間も、前の MP3 で公開を続ける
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
        refuse_waiting(&rec)?;
        if input.plan.use_master && rec.masters.is_empty() {
            return Err(bad("仕上げ版がまだありません"));
        }
        // 原本の長さが分かっていれば、切る長さをここで確かめる（分かっていなければ処理のときに確かめる）
        if let Some(a) = &rec.analysis {
            plan::decide(profiles::recommend(&rec.sources, &rec.details), a.duration, &input.plan)
                .map_err(bad)?;
        }
        if !db::set_plan(&conn, &id, input.rev, &input.plan).map_err(internal)? {
            return Err(conflict(
                "ほかの画面か処理で変わっていました。「編集」を押し直してから保存してください",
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

/// path に空のファイルを新しく作って、名前を押さえる。既にあれば false（既にあるファイルには触らない）。
fn claim(path: &Path) -> std::io::Result<bool> {
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// 後から足す音声の名前を押さえる。audio.<拡張子> が既にあれば（同時に足された、途中で失敗したなど）、
/// audio-<n>.<拡張子> にする。
fn claim_audio(folder: &Path, ext: &str) -> std::io::Result<(String, PathBuf)> {
    for n in 0..10000 {
        let file = if n == 0 { format!("audio{ext}") } else { format!("audio-{n}{ext}") };
        let path = folder.join(&file);
        if claim(&path)? {
            return Ok((file, path));
        }
    }
    Err(std::io::Error::other("空いている名前がありません"))
}

/// 仕上げ版の名前を、既にあるファイルを上書きせずに押さえる（空のファイルを create_new で作る）。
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
        if claim(&path)? {
            return Ok((file, path));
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

/// 仕上げ版（自分で仕上げたファイル）を足し、公開の MP3 をそれで作り直す（音には手を入れない）。
/// 前に上げた仕上げ版も原本も、そのまま残す。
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
        let part = take_upload(&st, &input, "仕上げ版")?;
        mastering::probe(&part).map_err(bad)?;
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        refuse_waiting(&db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?)?;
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

/// 音声の無い録音に、原本の音声を付ける（写真から先に登録した録音）。位置もあれば処理に回す。
/// 差し替えはしない（もう付いていれば 409。消して足し直す）。
async fn add_audio(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: UploadRef = parse_json(&body)?;
    let out = blocking(move || {
        let part = take_upload(&st, &input, "音声")?;
        mastering::probe(&part).map_err(bad)?;
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        if db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?.has_audio() {
            return Err(conflict("音声はもう付いています（差し替えるときは、消して足し直してください）"));
        }
        let folder = st.settings.originals_dir.join(&id);
        let (file, path) = claim_audio(&folder, &records::safe_ext(&input.name)).map_err(internal)?;
        if let Err(e) = move_into_claimed(&part, &path) {
            // 押さえただけの空のファイル（原本ではない）を片付ける
            let _ = std::fs::remove_file(&path);
            return Err(internal(e));
        }
        if !db::set_audio(&conn, &id, &file, &clip(&input.name, 200)).map_err(internal)? {
            // 同時に別の音声が付いた。移したファイルは原本なので消さずに残す（meta.json には載らない）
            return Err(conflict("音声はもう付いています（差し替えるときは、消して足し直してください）"));
        }
        let started = db::start_if_ready(&conn, &id).map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&folder, &rec, &pics).map_err(internal)?;
        if started {
            let _ = st.jobs.send(id.clone());
        }
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

/// 足す写真の番号。DB の写真と、フォルダにある原本 photo-<n> の次から（拡張子は問わない）。
/// 消した写真の番号を使い回すと公開のアドレスが同じになり、キャッシュに残った前の写真が出るので、
/// 残してある原本の番号も避ける。
fn next_photo_position(folder: &Path, existing: &[Photo]) -> std::io::Result<i64> {
    let files = std::fs::read_dir(folder)?.flatten().filter_map(|e| {
        let name = e.file_name().into_string().ok()?;
        name.strip_prefix("photo-")?.split('.').next()?.parse::<u32>().ok().map(i64::from)
    });
    Ok(files.chain(existing.iter().map(|p| p.position)).max().map_or(0, |m| m + 1))
}

/// 写真を足す（音声から先に登録した録音や、公開中の録音にも）。並びは今ある写真の後ろ。
/// 同じ録音に同時に足しても並びがぶつからないよう、DB の書き込みロックを取ってから番号を決める。
async fn add_photos(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: PhotosInput = parse_json(&body)?;
    if input.photos.is_empty() {
        return Err(bad("写真を選んでください"));
    }
    if input.photos.len() > records::PHOTOS_MAX {
        return Err(too_many_photos());
    }
    let out = blocking(move || {
        let mut conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let folder = st.settings.originals_dir.join(&id);
        // 縮小版は時間がかかるので、書き込みロックを取る前に作る（数はロックの中で確かめ直す）
        if db::get(&conn, &id).map_err(internal)?.is_none() {
            return Err(not_found());
        }
        if db::photos(&conn, &id).map_err(internal)?.len() + input.photos.len() > records::PHOTOS_MAX {
            return Err(too_many_photos());
        }
        let parts = make_photos(&st, &input.photos)?;
        let tx =
            conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(internal)?;
        // 置き場所は、ロックの中で読んだ公開をやめたかどうかで決める（set_visibility と同じロック）
        let hidden = db::get(&tx, &id).map_err(internal)?.ok_or_else(not_found)?.hidden;
        let existing = db::photos(&tx, &id).map_err(internal)?;
        if existing.len() + input.photos.len() > records::PHOTOS_MAX {
            return Err(too_many_photos());
        }
        let mut position = next_photo_position(&folder, &existing).map_err(internal)?;
        for part in &parts {
            let p = part.input;
            let ext = records::safe_ext(&p.original.name);
            // 原本の名前は既にあるファイルを避ける（前に途中で失敗して残ったものなど）。番号は飛んでもよい
            let (file, path) = loop {
                let file = format!("photo-{position}{ext}");
                let path = folder.join(&file);
                if claim(&path).map_err(internal)? {
                    break (file, path);
                }
                position += 1;
            };
            if let Err(e) = move_into_claimed(&part.original, &path) {
                let _ = std::fs::remove_file(&path);
                return Err(internal(e));
            }
            move_public_photo(&st, &id, position, part, hidden)?;
            db::insert_photo(&tx, &id, &photo_of(position, file, part)).map_err(internal)?;
            position += 1;
        }
        tx.commit().map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&folder, &rec, &pics).map_err(internal)?;
        // 公開中なら、公開の一覧に写真を足す
        if rec.published_rev.is_some() && !rec.hidden {
            st.publisher.rebuild();
        }
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

/// 写真を 1 枚消す。公開のファイル（大・小）を消し、登録から外す。原本は録音のフォルダに残す。
/// 公開をやめる・戻すとぶつからないよう、書き込みロックの中で消す。ファイルを先に消すので、
/// 途中で失敗しても登録が残り、もう一度消せる。
async fn delete_photo(
    State(st): State<AppState>,
    UrlPath((id, position)): UrlPath<(String, i64)>,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let out = blocking(move || {
        let mut conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let tx =
            conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(internal)?;
        if !db::delete_photo(&tx, &id, position).map_err(internal)? {
            return Err(not_found());
        }
        remove_public_photo(&st.settings, &id, position).map_err(internal)?;
        tx.commit().map_err(internal)?;
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        // 公開の一覧を先に直す（meta.json が書けなくても、消した写真を一覧に残さない）。まだ公開していない
        // 録音の写真も公開ディレクトリにあるので、外へ同期した分が残らないよう、いつも書き直す
        st.publisher.rebuild();
        records::write_meta_json(&st.settings.originals_dir.join(&id), &rec, &pics).map_err(internal)?;
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
struct VisibilityInput {
    hidden: bool,
}

/// 公開をやめる（hidden: true）・公開に戻す（false）。一度でも MP3 ができた録音だけ。
/// 公開のファイル（MP3・Original・写真）を公開ディレクトリと unlisted_dir の間で移し、公開の一覧を書き直す。
/// 移すのは書き込みロックの中（ワーカーの置き換えと写真の追加も同じロックの中で置き場所を決める）。
/// ファイルを移せなければ印も戻す。確定（commit）だけが失敗したときは、移したファイルを戻す。
async fn set_visibility(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    let input: VisibilityInput = parse_json(&body)?;
    let out = blocking(move || {
        let mut conn = db::open(&st.settings.db_path()).map_err(internal)?;
        let tx =
            conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(internal)?;
        let rec = db::get(&tx, &id).map_err(internal)?.ok_or_else(not_found)?;
        if rec.published_rev.is_none() {
            return Err(bad("まだ公開していません（音声と位置がそろうと、マスタリングして公開します）"));
        }
        if rec.hidden != input.hidden {
            let positions: Vec<i64> =
                db::photos(&tx, &id).map_err(internal)?.iter().map(|p| p.position).collect();
            db::set_hidden(&tx, &id, input.hidden).map_err(internal)?;
            move_files(&st.settings, &id, &positions, input.hidden).map_err(internal)?;
            if let Err(e) = tx.commit() {
                let _ = move_files(&st.settings, &id, &positions, !input.hidden);
                return Err(internal(e));
            }
        } else {
            drop(tx);
        }
        let rec = db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?;
        let pics = db::photos(&conn, &id).map_err(internal)?;
        drop(conn);
        records::write_meta_json(&st.settings.originals_dir.join(&id), &rec, &pics).map_err(internal)?;
        st.publisher.rebuild();
        Ok(admin_view(&rec, &pics))
    })
    .await?;
    Ok(Json(out))
}

async fn retry_recording(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult<StatusCode> {
    if !records::is_id(&id) {
        return Err(not_found());
    }
    blocking(move || {
        let conn = db::open(&st.settings.db_path()).map_err(internal)?;
        refuse_waiting(&db::get(&conn, &id).map_err(internal)?.ok_or_else(not_found)?)?;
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
    // 公開をやめた録音のファイルは、公開ディレクトリに無ければ unlisted_dir から出す（同じアドレスのまま）
    let preview = ServeDir::new(&state.settings.public_dir)
        .append_index_html_on_directories(false)
        .fallback(ServeDir::new(unlisted_dir(&state.settings)).append_index_html_on_directories(false));
    // 原本・仕上げ版のダウンロード（Range で途中から続けられる）。ファイル名は画面のリンクで付ける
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
        .route("/admin/api/definitions", get(|| async { Json(sources::definitions()) }))
        .route(
            "/admin/api/uploads/{uid}",
            get(upload_status).put(upload_chunk).layer(DefaultBodyLimit::disable()),
        )
        .route("/admin/api/recordings", get(list_recordings).post(create_recording))
        .route("/admin/api/recordings/{id}", axum::routing::patch(update_recording).delete(delete_recording))
        .route("/admin/api/recordings/{id}/retry", axum::routing::post(retry_recording))
        .route("/admin/api/recordings/{id}/visibility", axum::routing::put(set_visibility))
        .route("/admin/api/recordings/{id}/plan", axum::routing::put(put_plan))
        .route("/admin/api/recordings/{id}/masters", axum::routing::post(upload_master))
        .route("/admin/api/recordings/{id}/audio", axum::routing::post(add_audio))
        .route("/admin/api/recordings/{id}/photos", axum::routing::post(add_photos))
        .route("/admin/api/recordings/{id}/photos/{position}", axum::routing::delete(delete_photo))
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
    fn added_audio_never_takes_an_existing_name() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        assert_eq!(claim_audio(folder, ".wav").unwrap().0, "audio.wav");
        // 既にある audio.wav（前に押さえたもの・原本）には触らず、次の名前にする
        std::fs::write(folder.join("audio.wav"), b"original").unwrap();
        assert_eq!(claim_audio(folder, ".wav").unwrap().0, "audio-1.wav");
        assert_eq!(claim_audio(folder, ".flac").unwrap().0, "audio.flac");
        assert_eq!(std::fs::read(folder.join("audio.wav")).unwrap(), b"original");
    }

    #[test]
    fn a_photo_number_is_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        assert_eq!(next_photo_position(folder, &[]).unwrap(), 0);
        // 消した写真の原本（DB には無い）の番号も避ける。拡張子は問わない。写真でない名前は数えない
        for name in ["photo-0.jpg", "photo-3.heic", "photo-2", "photo-x.jpg", "audio-9.wav"] {
            std::fs::write(folder.join(name), b"original").unwrap();
        }
        assert_eq!(next_photo_position(folder, &[]).unwrap(), 4);
        // 原本のファイルが無くても、DB にある番号は避ける
        let pic = Photo {
            position: 6,
            file: "photo-6.jpg".into(),
            name: String::new(),
            width: 1,
            height: 1,
            made: 1,
        };
        assert_eq!(next_photo_position(folder, &[pic]).unwrap(), 7);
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
            "INSERT INTO recordings (id, title, recorded_on, status, created_at, updated_at)
             VALUES ('20261215-bbbbbb', 't', '2026-12-15', 'waiting', 0, 0)",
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
