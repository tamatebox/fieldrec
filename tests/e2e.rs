//! 実際にサーバーを起動し、分割アップロード → マスタリング → 公開 → 編集 → 削除を通す。
//! ffmpeg が無い環境では飛ばす。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fieldrec::auth::{AccessVerifier, Verifier};
use fieldrec::config::Settings;
use fieldrec::mastering;
use serde_json::{Value, json};

fn have(cmd: &str) -> bool {
    Command::new(cmd).arg("-version").output().is_ok_and(|o| o.status.success())
}

fn settings(dir: &Path, extra: &[(&str, &str)]) -> Settings {
    let mut vars: Vec<(String, String)> =
        vec![("FIELDREC_DATA_DIR".into(), dir.to_string_lossy().into_owned())];
    vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    Settings::from_lookup(|k| vars.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone()))
}

/// サーバーを別スレッドで起動し、待ち受けのアドレスを返す。
fn serve(settings: Settings, verifier: Option<Arc<dyn Verifier>>) -> SocketAddr {
    let (app, _worker) = fieldrec::build(settings, verifier).expect("build");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    rx.recv().unwrap()
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(ureq::Agent::config_builder().http_status_as_error(false).build())
}

/// コマンドを動かし、標準出力を返す。
fn stdout_of(cmd: &str, args: &[&str]) -> String {
    let out = Command::new(cmd).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 音声の中身（パケット）の MD5。入れ物のヘッダやタグは入らない
fn audio_md5(path: &Path) -> String {
    let p = path.to_str().unwrap();
    stdout_of(
        "ffmpeg",
        &["-hide_banner", "-loglevel", "error", "-i", p, "-map", "0:a", "-c", "copy", "-f", "md5", "-"],
    )
}

fn stream_count(path: &Path) -> usize {
    let p = path.to_str().unwrap();
    stdout_of("ffprobe", &["-v", "error", "-show_entries", "stream=index", "-of", "csv=p=0", p])
        .lines()
        .count()
}

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// 応答の Connection ヘッダー。本体を読まずに返す応答は "close"（読み残しがあるとサーバーが接続を閉じるので）
fn connection(res: &ureq::http::Response<ureq::Body>) -> Option<String> {
    res.headers().get("connection").map(|v| v.to_str().unwrap().to_string())
}

struct Client {
    base: String,
    agent: ureq::Agent,
}

impl Client {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn json(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = self.url(path);
        let res = match (method, body) {
            ("GET", _) => self.agent.get(&url).call(),
            ("DELETE", _) => self.agent.delete(&url).call(),
            ("POST", Some(b)) => self.agent.post(&url).send_json(b),
            ("POST", None) => self.agent.post(&url).send_empty(),
            ("PATCH", Some(b)) => self.agent.patch(&url).send_json(b),
            ("PUT", Some(b)) => self.agent.put(&url).send_json(b),
            _ => unreachable!(),
        };
        let mut res = res.unwrap();
        let status = res.status().as_u16();
        let text = res.body_mut().read_to_string().unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn put(&self, uid: &str, offset: usize, bytes: &[u8]) -> (u16, Value) {
        let url = self.url(&format!("/admin/api/uploads/{uid}?offset={offset}"));
        let mut res = self.agent.put(&url).send(bytes).unwrap();
        let status = res.status().as_u16();
        (status, serde_json::from_str(&res.body_mut().read_to_string().unwrap()).unwrap())
    }

    /// 2 つに分けて送る。間違った offset には 409 と今の大きさが返ること、
    /// GET で受け取り済みの大きさを聞けることも確かめる。
    /// （409 のときサーバーは本体を読まずに返すので、大きな本体だと接続が切れることがある。
    /// 画面は失敗したら GET で聞き直してから続ける）
    fn upload(&self, uid: &str, path: &Path) {
        let data = std::fs::read(path).unwrap();
        let half = data.len() / 2;
        assert_eq!(self.put(uid, 0, &data[..half]), (200, json!({"size": half})));
        // 409 は接続を閉じると知らせる。知らせないと、この Client は閉じられた接続に次の要求を送って切れる
        let url = self.url(&format!("/admin/api/uploads/{uid}?offset=0"));
        let mut res = self.agent.put(&url).send(&b"x"[..]).unwrap();
        assert_eq!((res.status().as_u16(), connection(&res).as_deref()), (409, Some("close")));
        let body: Value = serde_json::from_str(&res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(body["size"], half);
        let (_, body) = self.json("GET", &format!("/admin/api/uploads/{uid}"), None);
        assert_eq!(body["size"], half);
        assert_eq!(self.put(uid, half, &data[half..]), (200, json!({"size": data.len()})));
    }

    fn wait_status(&self, id: &str, want: &str) -> Value {
        let start = Instant::now();
        loop {
            let (_, list) = self.json("GET", "/admin/api/recordings", None);
            let rec = list.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
            if rec["status"] == want {
                return rec;
            }
            assert_ne!(rec["status"], "failed", "{rec}");
            assert!(start.elapsed() < Duration::from_secs(90), "時間切れ: {rec}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn read_index(public: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(public.join("data/recordings.json")).unwrap()).unwrap()
}

/// 公開の一覧で、その録音の properties が ok を満たすまで待って返す。
/// 一覧は DB を書いた後に書き直すので、ready になった直後はまだ前のままのことがある。
fn wait_props(public: &Path, id: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        if let Ok(bytes) = std::fs::read(public.join("data/recordings.json"))
            && let Ok(index) = serde_json::from_slice::<Value>(&bytes)
            && let Some(f) =
                index["features"].as_array().and_then(|a| a.iter().find(|f| f["properties"]["id"] == id))
            && ok(&f["properties"])
        {
            return f["properties"].clone();
        }
        assert!(start.elapsed() < Duration::from_secs(90), "時間切れ（{what}）: {id}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 公開の一覧に載るまで待つ。ready を見た直後に一覧を読むと、まだ載っていないことがある
fn wait_published(public: &Path, id: &str) {
    wait_props(public, id, "公開", |_| true);
}

/// 録ったままの MP3（raw）ができて公開の一覧に載るまで待つ。raw はマスタリングを終えて公開した後に作る。
fn wait_raw(public: &Path, id: &str) -> Value {
    wait_props(public, id, "raw", |p| !p["raw"].is_null())
}

#[test]
fn upload_master_publish_edit_delete() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1"), ("FIELDREC_SERVE_PUBLIC", "1")]);
    let public = s.public_dir.clone();
    let originals = s.originals_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };

    // ピンクノイズ（森の録音の代わり。-29 LUFS 前後で、どの型でも上げ幅の上限 +15dB の中で目標に届く）と写真
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let wav = src.join("ZOOM0001.WAV");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=8:c=pink:a=0.2:r=48000",
        "-ac",
        "2",
        "-c:a",
        "pcm_s24le",
        wav.to_str().unwrap(),
    ]);
    let jpg: PathBuf = src.join("p.jpg");
    ffmpeg(&["-f", "lavfi", "-i", "color=c=red:s=64x48", "-frames:v", "1", jpg.to_str().unwrap()]);

    let ids = ["0f8fad5b-d9cb-469f-a165-70867728950e", "1f8fad5b-d9cb-469f-a165-70867728950e"];
    c.upload(ids[0], &wav);
    c.upload(ids[1], &jpg);

    // 音声も写真も無いと断る
    let mut body = json!({
        "title": "夜明けの森", "sources": ["biophony", "geophony"], "recorded_on": "2026-12-15",
        "details": {"scene": ["森"], "species": "オオルリ", "kind": ["祭り"]}, "tags": "dawn, 鳥",
        "place": "Doi Suthep", "note": "1 行目\n2 行目", "lat": 18.8048, "lon": 98.9216,
        // 英語は入れられる項目だけ残る（人を選んでいないので行事・曲名は捨てる）
        "en": {"title": "Dawn in the forest", "species": "Narcissus flycatcher", "event": "x", "scene": "Forest"},
    });
    let (status, err) = c.json("POST", "/admin/api/recordings", Some(body.clone()));
    assert_eq!(status, 400, "{err}");
    // 音声と位置がそろっているので、すぐに処理する
    body["audio"] = json!({"upload": ids[0], "name": "ZOOM0001.WAV"});
    body["photos"] = json!([{"original": {"upload": ids[1], "name": "IMG_0001.HEIC"}}]);
    let (status, created) = c.json("POST", "/admin/api/recordings", Some(body));
    assert_eq!((status, &created["status"]), (201, &json!("processing")), "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("20261215-"));

    let rec = c.wait_status(&id, "ready");
    assert!(rec["gain_db"].as_f64().unwrap() > 5.0, "{rec}");
    // 選んでいない分類（人）の項目は捨てる。おすすめの型は「残す」で、それで作る
    assert_eq!(rec["details"], json!({"scene": ["森"], "species": "オオルリ"}), "{rec}");
    assert_eq!(rec["en"], json!({"title": "Dawn in the forest", "species": "Narcissus flycatcher"}), "{rec}");
    assert_eq!(rec["recommended"], "keep", "{rec}");
    // 受領書：使った型と値、測った値と、作った MP3 を測った値
    assert_eq!(rec["mastering"]["plan"]["profile"], "keep", "{rec}");
    assert_eq!(rec["mastering"]["plan"]["target_lufs"], -23.0, "{rec}");
    assert!(rec["mastering"]["output"]["tp"].as_f64().unwrap() <= mastering::PEAK_MAX_DBTP, "{rec}");
    assert!((rec["duration"].as_f64().unwrap() - 8.0).abs() < 0.1, "{rec}");
    assert_eq!(rec["preview_audio"], format!("preview/audio/{id}.mp3?v=0"));

    // 公開の一覧と MP3。「残す」は -23 LUFS 前後、真のピークは -1.0 dBTP 以下
    wait_published(&public, &id);
    let index = read_index(&public);
    let f = &index["features"][0];
    assert_eq!(f["properties"]["id"], id.as_str());
    assert_eq!(f["properties"]["sources"], json!(["biophony", "geophony"]));
    let defs: Value =
        serde_json::from_slice(&std::fs::read(public.join("data/definitions.json")).unwrap()).unwrap();
    assert_eq!(defs["order"], json!(["biophony", "geophony", "anthrophony", "radio"]));
    assert_eq!(f["geometry"]["coordinates"], json!([98.9216, 18.8048]));
    assert_eq!(f["properties"]["tags"], json!(["dawn", "鳥"]));
    assert_eq!(f["properties"]["en"], rec["en"]);
    // 縮小版はサーバーが原本から作る（WebP、名前に版）。小さい写真は大きくしない
    assert_eq!(
        f["properties"]["photos"][0],
        json!({"src": format!("photos/{id}-0-v1.webp"), "thumb": format!("photos/{id}-0-v1-s.webp"), "w": 64, "h": 48})
    );
    let mp3 = public.join(format!("audio/{id}.mp3"));
    let loud = mastering::measure(&mp3, &[]).unwrap();
    assert!((loud.i.unwrap() + 23.0).abs() < 1.5, "{loud:?}");
    assert!(loud.tp.unwrap() <= mastering::PEAK_MAX_DBTP, "{loud:?}");
    // 管理画面での試聴は、ブラウザにも Cloudflare にも残させない
    let res = c.agent.get(c.url(&format!("/admin/preview/audio/{id}.mp3"))).call().unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert_eq!(res.headers().get("cache-control").unwrap(), "private, no-store");
    // ディレクトリへの転送はしない（前置きの /admin/preview が落ちた先へ飛ぶので）
    assert_eq!(c.json("GET", "/admin/preview/audio", None).0, 404);
    assert!(public.join(format!("photos/{id}-0-v1.webp")).exists());
    // 録ったままの MP3（raw）：頭も終わりも切らず、音量も変えない（24bit の整数の原本なので下げない）
    let props = wait_raw(&public, &id);
    assert_eq!(
        (&props["raw"], &props["raw_offset"]),
        (&json!(format!("audio/{id}.raw.mp3")), &json!(0.0)),
        "{props}"
    );
    let raw = public.join(format!("audio/{id}.raw.mp3"));
    let (raw_loud, orig_loud) =
        (mastering::measure(&raw, &[]).unwrap(), mastering::measure(&wav, &[]).unwrap());
    assert!((raw_loud.i.unwrap() - orig_loud.i.unwrap()).abs() < 0.5, "{raw_loud:?} {orig_loud:?}");
    assert!((mastering::probe(&raw).unwrap().duration - 8.0).abs() < 0.1);
    // 原本はそのまま残り、メタデータの写しがある
    assert_eq!(std::fs::read(originals.join(&id).join("audio.wav")).unwrap(), std::fs::read(&wav).unwrap());
    assert!(originals.join(&id).join("photo-0.heic").exists());
    let meta: Value =
        serde_json::from_slice(&std::fs::read(originals.join(&id).join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["en"], rec["en"]);
    // 公開ページも出せる（開発用の設定）。英語のページは /en/（/en は /en/ へ回す）
    let (status, _) = c.json("GET", "/", None);
    assert_eq!(status, 200);
    for path in ["/en/", "/en"] {
        let res = c.agent.get(c.url(path)).call().unwrap();
        assert_eq!(res.status().as_u16(), 200, "{path}");
        assert!(res.into_body().read_to_string().unwrap().contains("<html lang=\"en\">"), "{path}");
    }

    // 文字だけの編集はすぐ一覧に出る。英語は渡すと置き換わり、長すぎれば断る
    let (status, _) = c.json(
        "PATCH",
        &format!("/admin/api/recordings/{id}"),
        Some(json!({"title": "朝の森", "en": {"title": "Morning forest", "note": "Line 1"}})),
    );
    assert_eq!(status, 200);
    let props = &read_index(&public)["features"][0]["properties"];
    assert_eq!(
        (&props["title"], &props["en"]),
        (&json!("朝の森"), &json!({"title": "Morning forest", "note": "Line 1"}))
    );
    let (status, err) = c.json(
        "PATCH",
        &format!("/admin/api/recordings/{id}"),
        Some(json!({"en": {"title": "x".repeat(361)}})),
    );
    assert_eq!(status, 400, "{err}");

    // 分類を変えても、おすすめの型が同じならやり直さない（rev は 0 のまま）
    let (status, view) = c.json(
        "PATCH",
        &format!("/admin/api/recordings/{id}"),
        Some(json!({"sources": ["geophony", "biophony"]})),
    );
    assert_eq!((status, &view["rev"], &view["status"]), (200, &json!(0), &json!("ready")), "{view}");
    // 主な音を人にして種類に祭りを入れると、おすすめが「そろえる」（-18 LUFS 前後）になり、やり直す。
    // その間も前の MP3 で公開を続ける
    let (status, view) = c.json(
        "PATCH",
        &format!("/admin/api/recordings/{id}"),
        Some(json!({"sources": ["anthrophony", "biophony"], "details": {"kind": ["祭り"]}})),
    );
    assert_eq!((status, &view["recommended"]), (200, &json!("even")), "{view}");
    assert_eq!(read_index(&public)["features"].as_array().unwrap().len(), 1);
    let rec = c.wait_status(&id, "ready");
    assert_eq!(
        (&rec["rev"], &rec["preview_audio"]),
        (&json!(1), &json!(format!("preview/audio/{id}.mp3?v=1")))
    );
    // 作りかけ（audio/<ID>.mp3.<乱数>.tmp）は残らない
    let leftovers: Vec<_> = std::fs::read_dir(public.join("audio"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(rec["mastering"]["plan"]["profile"], "even", "{rec}");
    let loud = mastering::measure(&mp3, &[]).unwrap();
    assert!((loud.i.unwrap() + 18.0).abs() < 1.5, "{loud:?}");
    let props = &read_index(&public)["features"][0]["properties"];
    assert_eq!(
        (&props["sources"], &props["details"]),
        (&json!(["anthrophony", "biophony"]), &json!({"kind": ["祭り"]}))
    );

    // 公開をやめると一覧から外れ、MP3・raw・写真は公開ディレクトリの外（_unlisted）に移る。
    // 公開ページのアドレスでは届かず、管理画面の試聴は同じアドレスで聴ける
    let unlisted = originals.join("_unlisted");
    let public_files = [
        format!("audio/{id}.mp3"),
        format!("audio/{id}.raw.mp3"),
        format!("photos/{id}-0-v1.webp"),
        format!("photos/{id}-0-v1-s.webp"),
    ];
    let visibility = format!("/admin/api/recordings/{id}/visibility");
    let (status, view) = c.json("PUT", &visibility, Some(json!({"hidden": true})));
    assert_eq!((status, &view["hidden"], &view["published"]), (200, &json!(true), &json!(true)), "{view}");
    assert_eq!(read_index(&public)["features"], json!([]));
    for rel in &public_files {
        assert!(!public.join(rel).exists() && unlisted.join(rel).exists(), "{rel}");
        assert_eq!(c.json("GET", &format!("/{rel}"), None).0, 404, "{rel}");
        assert_eq!(c.json("GET", &format!("/admin/preview/{rel}"), None).0, 200, "{rel}");
    }
    let meta: Value =
        serde_json::from_slice(&std::fs::read(originals.join(&id).join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["hidden"], true);
    // 公開をやめている間に足した写真も、公開ディレクトリではなく _unlisted に置く。一覧には出さない
    let more = "4f8fad5b-d9cb-469f-a165-70867728950e";
    c.upload(more, &jpg);
    let (status, view) = c.json(
        "POST",
        &format!("/admin/api/recordings/{id}/photos"),
        Some(json!({"photos": [{"original": {"upload": more, "name": "IMG_0002.HEIC"}}]})),
    );
    assert_eq!((status, &view["photos"][1]["position"]), (200, &json!(1)), "{view}");
    for rel in [format!("photos/{id}-1-v1.webp"), format!("photos/{id}-1-v1-s.webp")] {
        assert!(!public.join(&rel).exists() && unlisted.join(&rel).exists(), "{rel}");
        assert_eq!(c.json("GET", &format!("/admin/preview/{rel}"), None).0, 200, "{rel}");
    }
    assert_eq!(read_index(&public)["features"], json!([]));
    // 同じ指定をもう一度送っても変わらない。公開に戻すと、同じファイルで一覧に戻る
    assert_eq!(c.json("PUT", &visibility, Some(json!({"hidden": true}))).1["hidden"], true);
    let (status, view) = c.json("PUT", &visibility, Some(json!({"hidden": false})));
    assert_eq!((status, &view["hidden"]), (200, &json!(false)), "{view}");
    let props = &read_index(&public)["features"][0]["properties"];
    assert_eq!((&props["id"], &props["raw"]), (&json!(id), &json!(format!("audio/{id}.raw.mp3"))));
    let props = &read_index(&public)["features"][0]["properties"];
    assert_eq!(props["photos"].as_array().unwrap().len(), 2, "{props}");
    for rel in
        public_files.iter().chain([&format!("photos/{id}-1-v1.webp"), &format!("photos/{id}-1-v1-s.webp")])
    {
        assert!(public.join(rel).exists() && !unlisted.join(rel).exists(), "{rel}");
        assert_eq!(c.json("GET", &format!("/{rel}"), None).0, 200, "{rel}");
    }
    // 公開をやめたまま消しても、_unlisted に残さない
    assert_eq!(c.json("PUT", &visibility, Some(json!({"hidden": true}))).0, 200);

    // 消すと一覧と公開ファイルから外れ、原本は _deleted に移る
    let (status, _) = c.json("DELETE", &format!("/admin/api/recordings/{id}"), None);
    assert_eq!(status, 204);
    assert_eq!(read_index(&public)["features"], json!([]));
    assert!(!mp3.exists() && !raw.exists());
    for rel in &public_files {
        assert!(!unlisted.join(rel).exists(), "{rel}");
    }
    assert!(!originals.join(&id).exists());
    assert_eq!(std::fs::read_dir(originals.join("_deleted")).unwrap().count(), 1);
}

/// JPEG の先頭（SOI の後）に EXIF（向き 6 = 右に 90° 回して見る、GPS）を入れる。
fn with_exif(jpg: &[u8]) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    // IFD0：向きと GPS の IFD（38 バイト目）
    tiff.extend_from_slice(&[2, 0]);
    tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
    tiff.extend_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 38, 0, 0, 0]);
    tiff.extend_from_slice(&[0, 0, 0, 0]);
    // GPS IFD：版と緯度の N
    tiff.extend_from_slice(&[2, 0]);
    tiff.extend_from_slice(&[0, 0, 1, 0, 4, 0, 0, 0, 2, 2, 0, 0]);
    tiff.extend_from_slice(&[1, 0, 2, 0, 2, 0, 0, 0, b'N', 0, 0, 0]);
    tiff.extend_from_slice(&[0, 0, 0, 0]);
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&tiff);
    let len = (app1.len() + 2) as u16;
    let mut out = jpg[..2].to_vec();
    out.extend_from_slice(&[0xff, 0xe1]);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&app1);
    out.extend_from_slice(&jpg[2..]);
    out
}

/// 縮小版はサーバーが原本から作る：向き（EXIF）を直し、EXIF・GPS は入れない。原本はそのまま残す。
/// 読めない写真は断る。前の版（ブラウザで作った JPEG）の写真は、起動したときに作り直して前のファイルを消す
#[test]
fn photos_are_made_from_originals_on_the_server() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let originals = s.originals_dir.clone();
    let db_path = s.db_path();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    let plain = tmp.path().join("plain.jpg");
    ffmpeg(&["-f", "lavfi", "-i", "testsrc2=s=64x48", "-frames:v", "1", plain.to_str().unwrap()]);
    let jpg = tmp.path().join("exif.jpg");
    std::fs::write(&jpg, with_exif(&std::fs::read(&plain).unwrap())).unwrap();
    let uid = |n: u32| format!("{n:08x}-d9cb-469f-a165-70867728950e");

    // 写真でないものは断る（何も残さない）
    let txt = tmp.path().join("note.txt");
    std::fs::write(&txt, "not a picture").unwrap();
    c.upload(&uid(1), &txt);
    let base = json!({"title": "向き", "sources": ["geophony"], "recorded_on": "2026-12-19", "lat": 35.0, "lon": 135.7});
    let mut body = base.clone();
    body["photos"] = json!([{"original": {"upload": uid(1), "name": "note.jpg"}}]);
    let (status, err) = c.json("POST", "/admin/api/recordings", Some(body));
    assert!(status == 400 && err["error"].as_str().unwrap().contains("note.jpg"), "{status} {err}");

    c.upload(&uid(2), &jpg);
    let mut body = base.clone();
    body["photos"] = json!([{"original": {"upload": uid(2), "name": "IMG_0001.JPG"}}]);
    let (status, view) = c.json("POST", "/admin/api/recordings", Some(body));
    assert_eq!(status, 201, "{view}");
    let id = view["id"].as_str().unwrap().to_string();
    // 原本は送ったまま（EXIF も残る）
    assert_eq!(std::fs::read(originals.join(&id).join("photo-0.jpg")).unwrap(), std::fs::read(&jpg).unwrap());
    // 写真だけなので待ち。公開はしないが、縮小版は _unlisted ではなく公開の場所に作って、試聴のアドレスで見られる
    let large = std::fs::read(public.join(format!("photos/{id}-0-v1.webp"))).unwrap();
    let small = std::fs::read(public.join(format!("photos/{id}-0-v1-s.webp"))).unwrap();
    for b in [&large, &small] {
        assert_eq!(&b[8..12], b"WEBP");
        let has = |w: &[u8]| b.windows(w.len()).any(|x| x == w);
        assert!(!has(b"EXIF") && !has(b"Exif") && !has(b"XMP "), "メタデータが残っている");
    }
    // 64×48 を右に 90° 回すと 48×64（縦長なので、サムネイルは 4:3 に真ん中で切って 48×36）。管理画面の見本は小さい方
    let size = |rel: String| {
        let p = public.join(rel);
        stdout_of(
            "ffprobe",
            &["-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0", p.to_str().unwrap()],
        )
        .trim()
        .to_string()
    };
    assert_eq!(size(format!("photos/{id}-0-v1.webp")), "48,64");
    assert_eq!(size(format!("photos/{id}-0-v1-s.webp")), "48,36");
    assert_eq!(view["photos"][0]["thumb"], format!("preview/photos/{id}-0-v1-s.webp"), "{view}");

    // 前の版の写真にする（ブラウザで作った JPEG の名前、版 0）。起動し直すと作り直し、前のファイルを消す
    let legacy = [public.join(format!("photos/{id}-0.jpg")), public.join(format!("photos/{id}-0-s.jpg"))];
    for f in &legacy {
        std::fs::copy(&plain, f).unwrap();
    }
    for f in [format!("photos/{id}-0-v1.webp"), format!("photos/{id}-0-v1-s.webp")] {
        std::fs::remove_file(public.join(f)).unwrap();
    }
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute("UPDATE photos SET made = 0, width = 64, height = 48", []).unwrap();
    drop(conn);
    let c = Client {
        base: format!("http://{}", serve(settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]), None)),
        agent: agent(),
    };
    let start = Instant::now();
    loop {
        let (_, list) = c.json("GET", "/admin/api/recordings", None);
        let view = list.as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).cloned().unwrap();
        if view["photos"][0]["thumb"] == format!("preview/photos/{id}-0-v1-s.webp") && !legacy[0].exists() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "作り直さない: {view}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(legacy.iter().all(|f| !f.exists()));
    assert_eq!(size(format!("photos/{id}-0-v1.webp")), "48,64");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let made: (i64, i64, i64) = conn
        .query_row("SELECT made, width, height FROM photos", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(made, (1, 48, 64));
    assert_eq!(std::fs::read(originals.join(&id).join("photo-0.jpg")).unwrap(), std::fs::read(&jpg).unwrap());
}

/// 写真だけ（スマホから）や音声だけ（PC から）で登録し、もう一方を後から足す。
/// 音声と位置がそろうまで、処理も公開もしない。
#[test]
fn audio_and_photos_in_either_order() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let originals = s.originals_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    let wav = tmp.path().join("261203_0007.WAV");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=4:c=pink:a=0.08:r=48000",
        "-c:a",
        "pcm_s16le",
        wav.to_str().unwrap(),
    ]);
    let jpg = tmp.path().join("p.jpg");
    ffmpeg(&["-f", "lavfi", "-i", "color=c=green:s=64x48", "-frames:v", "1", jpg.to_str().unwrap()]);
    let uid = |n: u32| format!("{n:08x}-d9cb-469f-a165-70867728950e");
    // 写真 1 枚（原本だけ）を上げて、登録に渡す形にする
    let photo = |n: u32| {
        c.upload(&uid(n), &jpg);
        json!({"original": {"upload": uid(n), "name": format!("IMG_{n}.HEIC")}})
    };
    let base = json!({"title": "写真から", "sources": ["biophony"], "recorded_on": "2026-12-03"});

    // 写真が先（位置はまだ無い）。音声も位置も無いので待つ
    let mut body = base.clone();
    body["photos"] = json!([photo(0x10)]);
    let (status, view) = c.json("POST", "/admin/api/recordings", Some(body));
    assert_eq!(
        (status, &view["status"], &view["original"], &view["lat"]),
        (201, &json!("waiting"), &Value::Null, &Value::Null),
        "{view}"
    );
    let a = view["id"].as_str().unwrap().to_string();
    let at = |rest: &str| format!("/admin/api/recordings/{a}{rest}");
    // 待ちの間は、マスタリングの操作を断る。まだ公開していないので、公開をやめることもできない
    assert_eq!(c.json("POST", &at("/retry"), None).0, 400);
    assert_eq!(c.json("PUT", &at("/visibility"), Some(json!({"hidden": true}))).0, 400);
    assert_eq!(c.json("PUT", &at("/plan"), Some(json!({"rev": 0, "plan": {}}))).0, 400);
    c.upload(&uid(0x20), &wav);
    assert_eq!(c.json("POST", &at("/masters"), Some(json!({"upload": uid(0x20), "name": "m.wav"}))).0, 400);
    // 位置を足しても、音声がまだ無いので待つ。公開もしない
    let (status, view) = c.json("PATCH", &at(""), Some(json!({"lat": 18.8, "lon": 98.9})));
    assert_eq!((status, &view["status"]), (200, &json!("waiting")), "{view}");
    assert_eq!(read_index(&public)["features"], json!([]));
    // 音声を足すと、そろったので処理して公開する
    let (status, view) =
        c.json("POST", &at("/audio"), Some(json!({"upload": uid(0x20), "name": "261203_0007.WAV"})));
    assert_eq!((status, &view["status"], &view["rev"]), (200, &json!("processing"), &json!(1)), "{view}");
    let rec = c.wait_status(&a, "ready");
    assert_eq!(rec["original"], format!("originals/{a}/audio.wav"));
    assert_eq!(std::fs::read(originals.join(&a).join("audio.wav")).unwrap(), std::fs::read(&wav).unwrap());
    wait_published(&public, &a);
    let f = &read_index(&public)["features"][0];
    assert_eq!((&f["properties"]["id"], &f["geometry"]["coordinates"]), (&json!(a), &json!([98.9, 18.8])));
    assert_eq!(f["properties"]["photos"].as_array().unwrap().len(), 1);
    // 音声は差し替えない
    c.upload(&uid(0x21), &wav);
    assert_eq!(c.json("POST", &at("/audio"), Some(json!({"upload": uid(0x21), "name": "x.wav"}))).0, 409);

    // 音声が先（位置は写真から後で）
    c.upload(&uid(0x30), &wav);
    let mut body = base.clone();
    body["title"] = json!("音声から");
    body["audio"] = json!({"upload": uid(0x30), "name": "261203_0007.WAV"});
    let (status, view) = c.json("POST", "/admin/api/recordings", Some(body));
    assert_eq!((status, &view["status"], &view["lat"]), (201, &json!("waiting"), &Value::Null), "{view}");
    let b = view["id"].as_str().unwrap().to_string();
    let bt = |rest: &str| format!("/admin/api/recordings/{b}{rest}");
    let (status, view) = c.json("POST", &bt("/photos"), Some(json!({"photos": [photo(0x40)]})));
    assert_eq!(
        (status, &view["status"], &view["photos"][0]["position"]),
        (200, &json!("waiting"), &json!(0)),
        "{view}"
    );
    // 合わせて 10 枚を超える分は断る（アップロードを確かめる前に）
    let many: Vec<Value> = (0..10).map(|_| json!({"original": {"upload": uid(0x50)}})).collect();
    let (status, err) = c.json("POST", &bt("/photos"), Some(json!({"photos": many})));
    assert!(status == 400 && err["error"].as_str().unwrap().contains("10 枚"), "{status} {err}");
    // 位置を足すと、そろったので処理して公開する
    let (status, view) = c.json("PATCH", &bt(""), Some(json!({"lat": 35.0, "lon": 135.7})));
    assert_eq!((status, &view["status"]), (200, &json!("processing")), "{view}");
    c.wait_status(&b, "ready");
    // 公開中の録音にも写真を足せ、公開の一覧に出る。並びは今ある写真の後ろ
    let (status, view) = c.json("POST", &bt("/photos"), Some(json!({"photos": [photo(0x60)]})));
    assert_eq!((status, &view["photos"][1]["position"]), (200, &json!(1)), "{view}");
    let index = read_index(&public);
    let f =
        index["features"].as_array().unwrap().iter().find(|f| f["properties"]["id"] == b.as_str()).unwrap();
    assert_eq!(f["properties"]["photos"][1]["thumb"], format!("photos/{b}-1-v1-s.webp"));
    assert!(public.join(format!("photos/{b}-1-v1.webp")).exists());
    assert!(
        originals.join(&b).join("photo-0.heic").exists() && originals.join(&b).join("photo-1.heic").exists()
    );
    let meta: Value =
        serde_json::from_slice(&std::fs::read(originals.join(&b).join("meta.json")).unwrap()).unwrap();
    assert_eq!(
        (meta["audio_file"].as_str(), meta["photos"].as_array().unwrap().len()),
        (Some("audio.wav"), 2)
    );

    // 写真を 1 枚だけ消す：公開のファイルと一覧と meta.json から外れ、原本は残る
    let feature_photos = || {
        let index = read_index(&public);
        let f = index["features"].as_array().unwrap().iter().find(|f| f["properties"]["id"] == b.as_str());
        f.unwrap()["properties"]["photos"].clone()
    };
    let unlisted = originals.join("_unlisted");
    let rels = |n: u32| [format!("photos/{b}-{n}-v1.webp"), format!("photos/{b}-{n}-v1-s.webp")];
    let (status, view) = c.json("DELETE", &bt("/photos/1"), None);
    assert_eq!((status, view["photos"].as_array().unwrap().len()), (200, 1), "{view}");
    assert_eq!(view["photos"][0]["position"], 0);
    for rel in rels(1) {
        assert!(!public.join(&rel).exists(), "{rel}");
        assert_eq!(c.json("GET", &format!("/{rel}"), None).0, 404, "{rel}");
    }
    assert!(rels(0).iter().all(|rel| public.join(rel).exists()));
    assert_eq!(feature_photos().as_array().unwrap().len(), 1);
    let original = originals.join(&b).join("photo-1.heic");
    assert_eq!(std::fs::read(&original).unwrap(), std::fs::read(&jpg).unwrap());
    let meta: Value =
        serde_json::from_slice(&std::fs::read(originals.join(&b).join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["photos"].as_array().unwrap().len(), 1);
    // もう無い写真と、無い録音は 404
    assert_eq!(c.json("DELETE", &bt("/photos/1"), None).0, 404);
    assert_eq!(c.json("DELETE", "/admin/api/recordings/20261203-000000/photos/0", None).0, 404);
    // 消した番号は、拡張子が違っても使い回さない（公開のアドレスが前の写真と同じにならないように）
    let mut other = photo(0x70);
    other["original"]["name"] = json!("IMG_70.JPG");
    let (status, view) = c.json("POST", &bt("/photos"), Some(json!({"photos": [other]})));
    assert_eq!((status, &view["photos"][1]["position"]), (200, &json!(2)), "{view}");
    // 公開をやめた録音でも消せる。戻しても出てこない
    assert_eq!(c.json("PUT", &bt("/visibility"), Some(json!({"hidden": true}))).0, 200);
    assert!(rels(2).iter().all(|rel| unlisted.join(rel).exists()));
    assert_eq!(c.json("DELETE", &bt("/photos/2"), None).0, 200);
    assert!(rels(2).iter().all(|rel| !unlisted.join(rel).exists() && !public.join(rel).exists()));
    assert_eq!(c.json("PUT", &bt("/visibility"), Some(json!({"hidden": false}))).0, 200);
    assert_eq!(feature_photos().as_array().unwrap().len(), 1);
    // 最後の 1 枚も消せる
    let (status, view) = c.json("DELETE", &bt("/photos/0"), None);
    assert_eq!((status, &view["photos"], &view["status"]), (200, &json!([]), &json!("ready")), "{view}");
    assert_eq!(feature_photos(), json!([]));
}

/// 4 チャンネルの録音（レコーダーの内蔵マイク＋外部入力など）は、ステレオにまとめて公開する。
#[test]
fn mixes_more_than_two_channels_down_to_stereo() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    let wav = tmp.path().join("4ch.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=3:c=pink:a=0.1:r=48000",
        "-af",
        "aformat=channel_layouts=quad",
        "-c:a",
        "pcm_s24le",
        wav.to_str().unwrap(),
    ]);
    assert_eq!(mastering::probe(&wav).unwrap().channels, 4);
    let uid = "5f8fad5b-d9cb-469f-a165-70867728950e";
    c.upload(uid, &wav);
    let (status, created) = c.json(
        "POST",
        "/admin/api/recordings",
        Some(json!({"title": "4ch", "sources": ["anthrophony"], "recorded_on": "2026-12-01", "lat": 1, "lon": 2,
                    "audio": {"upload": uid, "name": "4ch.wav"}})),
    );
    assert_eq!(status, 201, "{created}");
    let id = created["id"].as_str().unwrap();
    c.wait_status(id, "ready");
    assert_eq!(mastering::probe(&public.join(format!("audio/{id}.mp3"))).unwrap().channels, 2);
}

/// source を主な音にして登録する。
fn create(c: &Client, uid: &str, path: &Path, source: &str) -> String {
    c.upload(uid, path);
    let name = path.file_name().unwrap().to_str().unwrap();
    let (status, created) = c.json(
        "POST",
        "/admin/api/recordings",
        Some(json!({"title": name, "sources": [source], "recorded_on": "2026-12-01", "lat": 1, "lon": 2,
                    "audio": {"upload": uid, "name": name}})),
    );
    assert_eq!(status, 201, "{created}");
    created["id"].as_str().unwrap().to_string()
}

/// 録ったままの MP3（raw。画面では Original）：0 dBFS を超える 32bit float の原本だけは、割れないところまで
/// 下げる。整数の原本は、いちばん端の値（16bit の -32768）まで振れていても下げない。AAC の原本がデコードで
/// わずかに超えるのも下げない。頭を切ると、手を入れた MP3 とずれる秒数を一覧に出す。マスタリングをやり直しても
/// 作り直さない。起動したときは、公開中で raw の無いものを作る。
/// （素材は決まった形の合成の音）
#[test]
fn raw_is_the_original_as_recorded() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    // 32bit float で、ピークが +6 dBFS ある音
    let wav = tmp.path().join("over.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=2*sin(2*PI*440*t):s=48000:d=6",
        "-c:a",
        "pcm_f32le",
        wav.to_str().unwrap(),
    ]);
    let id = create(&c, "bf8fad5b-d9cb-469f-a165-70867728950e", &wav, "anthrophony");
    c.wait_status(&id, "ready");
    let props = wait_raw(&public, &id);
    assert_eq!(props["raw_offset"], 0.0, "{props}");
    let raw = public.join(format!("audio/{id}.raw.mp3"));
    let loud = mastering::measure(&raw, &[]).unwrap();
    // ピークは -1.0 dBFS まで下げてある（MP3 にすると少し出ることがある）。下げた分だけ小さい
    assert!(loud.tp.unwrap() <= mastering::PEAK_MAX_DBTP + 0.5, "{loud:?}");
    let orig = mastering::measure(&wav, &[]).unwrap();
    assert!((orig.i.unwrap() - loud.i.unwrap() - 7.0).abs() < 1.0, "{orig:?} {loud:?}");

    // 16bit で -32768 まで振れている（割れて録れた）原本は、整数なので下げない
    let s16 = tmp.path().join("clipped16.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=-1.5*sin(2*PI*440*t):s=48000:d=4",
        "-c:a",
        "pcm_s16le",
        s16.to_str().unwrap(),
    ]);
    let id16 = create(&c, "cf8fad5b-d9cb-469f-a165-70867728950e", &s16, "anthrophony");
    c.wait_status(&id16, "ready");
    wait_raw(&public, &id16);
    let (raw16, orig16) = (
        mastering::measure(&public.join(format!("audio/{id16}.raw.mp3")), &[]).unwrap(),
        mastering::measure(&s16, &[]).unwrap(),
    );
    assert!((raw16.i.unwrap() - orig16.i.unwrap()).abs() < 0.3, "{raw16:?} {orig16:?}");

    // 割れて録れた音を AAC にしたもの（デコードすると 0 dBFS を少し超える。iPhone の .m4a と同じ）も下げない。
    // 前は超えた分と 1 dB を下げていた（この素材で 2 dB 近く）
    let aac = tmp.path().join("clipped.m4a");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=clip(3*sin(2*PI*440*t)\\,-1\\,1):s=48000:d=4",
        "-c:a",
        "aac",
        aac.to_str().unwrap(),
    ]);
    // 素材が本当に 0 dBFS を超えているかは、サンプルのピークで見る（measure の tp は、サンプルの間の山も入れた真のピーク）
    let peak_aac = mastering::sample_peak(&aac).unwrap().unwrap();
    assert!(peak_aac > 0.0, "素材が 0 dBFS を超えていない: {peak_aac}");
    let orig_aac = mastering::measure(&aac, &[]).unwrap();
    let id_aac = create(&c, "df8fad5b-d9cb-469f-a165-70867728950e", &aac, "anthrophony");
    c.wait_status(&id_aac, "ready");
    wait_raw(&public, &id_aac);
    let raw_aac = mastering::measure(&public.join(format!("audio/{id_aac}.raw.mp3")), &[]).unwrap();
    assert!((raw_aac.i.unwrap() - orig_aac.i.unwrap()).abs() < 0.3, "{raw_aac:?} {orig_aac:?}");

    // 頭を 1.5 秒切ると、手を入れた MP3 は raw より 1.5 秒遅れて始まる。続けてもう 1 回やり直す
    // （処理は 1 件ずつなので、2 回目が終われば 1 回目の後の raw の確かめも済んでいる）。raw は作り直さない
    let made = std::fs::metadata(&raw).unwrap().modified().unwrap();
    let plan_url = format!("/admin/api/recordings/{id}/plan");
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 0, "plan": {"trim_start": 1.5}}))).0, 200);
    c.wait_status(&id, "ready");
    wait_props(&public, &id, "raw_offset 1.5", |p| p["raw_offset"] == 1.5);
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 1, "plan": {"trim_start": 1.0}}))).0, 200);
    c.wait_status(&id, "ready");
    wait_props(&public, &id, "raw_offset 1.0", |p| p["raw_offset"] == 1.0);
    assert_eq!(std::fs::metadata(&raw).unwrap().modified().unwrap(), made);

    // raw が無くなっていても、起動し直すと作る
    std::fs::remove_file(&raw).unwrap();
    serve(settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]), None);
    let start = Instant::now();
    while !raw.is_file() {
        assert!(start.elapsed() < Duration::from_secs(90), "起動し直しても raw ができない");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 8kHz の受信の録音のように、サンプルの間に大きなピークが出る素材でも、MP3 の真のピークを上限の下に収める。
/// （素材は決まった形の合成の音。前のコードは、48kHz にする前にサンプルのピークでリミットしていたので、
/// この素材で 0 dBTP まで出ていた）
#[test]
fn keeps_the_true_peak_of_a_low_rate_recording() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    // 静かなノイズに、1 秒ごとに 50ms の 2kHz（標本が山の頂点から 45° ずれる）を重ねる
    let wav = tmp.path().join("r8k.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=8:c=pink:a=0.02:r=8000",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.9*sin(2*PI*2000*t+PI/4)*lt(mod(t\\,1)\\,0.05):s=8000:d=8",
        "-filter_complex",
        "amix=inputs=2:normalize=0",
        "-ac",
        "1",
        "-c:a",
        "pcm_s16le",
        wav.to_str().unwrap(),
    ]);
    let id = create(&c, "6f8fad5b-d9cb-469f-a165-70867728950e", &wav, "radio");
    let rec = c.wait_status(&id, "ready");
    let loud = mastering::measure(&public.join(format!("audio/{id}.mp3")), &[]).unwrap();
    assert!(loud.tp.unwrap() <= mastering::PEAK_MAX_DBTP, "{loud:?} {rec}");
    assert_eq!(rec["mastering"]["sample_rate"], 48000);
    // 主な音がラジオなら受信音の型で作り、操作音を探さない
    assert_eq!(rec["mastering"]["plan"]["profile"], "radio", "{rec}");
    assert_eq!(rec["mastering"]["suggestion"], Value::Null, "{rec}");
    assert_eq!(rec["suggestion"], Value::Null, "{rec}");
}

/// 頭と終わりの 20Hz 以下の大きな山（レコーダーを持つ・止めるときの接触）は、切る候補として出す。
/// 自動では切らない。（素材は決まった形の合成の音）
#[test]
fn edge_rumble_becomes_a_trim_candidate() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let addr = serve(settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]), None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    // 40 秒のピンクノイズに、0.1〜0.4 秒と 38.5〜38.8 秒だけ 5Hz の大きな揺れを足す
    let wav = tmp.path().join("edges.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=40:c=pink:a=0.03:r=48000",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.5*sin(2*PI*5*t)*(between(t\\,0.1\\,0.4)+between(t\\,38.5\\,38.8)):s=48000:d=40",
        "-filter_complex",
        "amix=inputs=2:normalize=0",
        "-ac",
        "2",
        "-c:a",
        "pcm_s24le",
        wav.to_str().unwrap(),
    ]);
    let id = create(&c, "7f8fad5b-d9cb-469f-a165-70867728950e", &wav, "geophony");
    let rec = c.wait_status(&id, "ready");
    let sug = &rec["mastering"]["suggestion"];
    // 画面にも同じ候補を渡す（「編集」の切る長さの欄に入れておく）
    assert_eq!(&rec["suggestion"], sug, "{rec}");
    let start = sug["trim_start"].as_f64().unwrap();
    let end = sug["trim_end"].as_f64().unwrap();
    assert!((0.6..=1.0).contains(&start) && (1.3..=1.8).contains(&end), "{sug}");
    assert_eq!(sug["likely"], true, "{sug}");
    // 候補では切らない（画面が編集の欄に入れ、保存したときだけ使う）
    assert_eq!(rec["mastering"]["plan"]["trim_start"], 0.0);
    assert!((rec["duration"].as_f64().unwrap() - 40.0).abs() < 0.1, "{rec}");
    // 同じ原本でも、主な音をラジオにすると受信音の型で作り直し、操作音を探さない（画面にも候補を渡さない）
    let (status, view) =
        c.json("PATCH", &format!("/admin/api/recordings/{id}"), Some(json!({"sources": ["radio"]})));
    assert_eq!(status, 200, "{view}");
    let rec = c.wait_status(&id, "ready");
    assert_eq!(
        (&rec["recommended"], &rec["mastering"]["plan"]["profile"]),
        (&json!("radio"), &json!("radio")),
        "{rec}"
    );
    assert_eq!(rec["mastering"]["suggestion"], Value::Null, "{rec}");
    assert_eq!(rec["suggestion"], Value::Null, "{rec}");
}

/// マスタリングの上書き（rev が古ければ断る）、仕上げ版、原本のダウンロード。
#[test]
fn plan_own_master_and_downloads() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg が無いので飛ばす");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]);
    let public = s.public_dir.clone();
    let originals = s.originals_dir.clone();
    let addr = serve(s, None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    let wav = tmp.path().join("ZOOM0002.WAV");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=8:c=pink:a=0.2:r=48000",
        "-ac",
        "2",
        "-c:a",
        "pcm_s24le",
        wav.to_str().unwrap(),
    ]);
    let id = create(&c, "8f8fad5b-d9cb-469f-a165-70867728950e", &wav, "biophony");
    c.wait_status(&id, "ready");
    let mp3 = public.join(format!("audio/{id}.mp3"));
    let folder = originals.join(&id);
    let plan_url = format!("/admin/api/recordings/{id}/plan");

    // 型を「そろえる」にして、頭と終わりを 1 秒ずつ切る。rev 0 の画面から保存して rev 1 になる
    let plan = json!({"profile": "even", "trim_start": 1, "trim_end": 1});
    let (status, view) = c.json("PUT", &plan_url, Some(json!({"rev": 0, "plan": plan})));
    assert_eq!(status, 200, "{view}");
    assert_eq!(
        (&view["rev"], &view["plan"]),
        (&json!(1), &json!({"profile": "even", "trim_start": 1.0, "trim_end": 1.0}))
    );
    let rec = c.wait_status(&id, "ready");
    assert!((rec["duration"].as_f64().unwrap() - 6.0).abs() < 0.1, "{rec}");
    assert_eq!(rec["mastering"]["plan"]["trim_start"], 1.0);
    assert_eq!((&rec["mastering"]["plan"]["profile"], &rec["recommended"]), (&json!("even"), &json!("keep")));
    wait_props(&public, &id, "raw_offset 1.0", |p| p["raw_offset"] == 1.0);
    let loud = mastering::measure(&mp3, &[]).unwrap();
    assert!((loud.i.unwrap() + 18.0).abs() < 1.5, "{loud:?}");
    // 古い rev の画面からは保存できない。範囲外や、長すぎる切り方、まだ無い仕上げ版も断る
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 0, "plan": {}}))).0, 409);
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 1, "plan": {"target_lufs": -5}}))).0, 400);
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 1, "plan": {"profile": "music"}}))).0, 400);
    assert_eq!(
        c.json("PUT", &plan_url, Some(json!({"rev": 1, "plan": {"trim_start": 4, "trim_end": 4}}))).0,
        400
    );
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": 1, "plan": {"use_master": true}}))).0, 400);
    assert_eq!(c.json("GET", "/admin/api/recordings", None).1[0]["rev"], 1);

    // 仕上げ版（ジャケットの絵が入った MP3）。音声をそのまま写し、絵は入れない
    let jpg = tmp.path().join("cover.jpg");
    ffmpeg(&["-f", "lavfi", "-i", "color=c=blue:s=64x64", "-frames:v", "1", jpg.to_str().unwrap()]);
    let mine = tmp.path().join("mine.mp3");
    ffmpeg(&[
        "-i",
        wav.to_str().unwrap(),
        "-i",
        jpg.to_str().unwrap(),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "libmp3lame",
        "-q:a",
        "2",
        "-c:v",
        "mjpeg",
        "-disposition:v",
        "attached_pic",
        mine.to_str().unwrap(),
    ]);
    assert_eq!(stream_count(&mine), 2);
    c.upload("9f8fad5b-d9cb-469f-a165-70867728950e", &mine);
    let (status, view) = c.json(
        "POST",
        &format!("/admin/api/recordings/{id}/masters"),
        Some(json!({"upload": "9f8fad5b-d9cb-469f-a165-70867728950e", "name": "mine.mp3"})),
    );
    assert_eq!(status, 201, "{view}");
    assert_eq!(view["masters"][0]["file"], "master-1.mp3");
    assert_eq!(view["plan"]["use_master"], true);
    let rec = c.wait_status(&id, "ready");
    assert_eq!(
        (&rec["mastering"]["source"], &rec["mastering"]["copied"]),
        (&json!("master"), &json!(true)),
        "{rec}"
    );
    assert_eq!(stream_count(&mp3), 1);
    assert_eq!(audio_md5(&mp3), audio_md5(&mine));
    // 仕上げ版は頭を切っていないので、raw とのずれは 0
    wait_props(&public, &id, "raw_offset 0", |p| p["raw_offset"] == 0.0);

    // もう 1 つ上げると master-2 になり、前の仕上げ版も原本もそのまま残る
    c.upload("af8fad5b-d9cb-469f-a165-70867728950e", &wav);
    let (status, _) = c.json(
        "POST",
        &format!("/admin/api/recordings/{id}/masters"),
        Some(json!({"upload": "af8fad5b-d9cb-469f-a165-70867728950e", "name": "mine2.wav"})),
    );
    assert_eq!(status, 201);
    let rec = c.wait_status(&id, "ready");
    assert_eq!(
        (&rec["mastering"]["master"], &rec["mastering"]["copied"]),
        (&json!("master-2.wav"), &json!(false))
    );
    assert_eq!(std::fs::read(folder.join("master-1.mp3")).unwrap(), std::fs::read(&mine).unwrap());
    assert_eq!(std::fs::read(folder.join("master-2.wav")).unwrap(), std::fs::read(&wav).unwrap());
    assert_eq!(std::fs::read(folder.join("audio.wav")).unwrap(), std::fs::read(&wav).unwrap());
    let meta: Value = serde_json::from_slice(&std::fs::read(folder.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["masters"].as_array().unwrap().len(), 2);

    // 原本のダウンロード：同じバイト、保存させる、残させない、途中から取れる
    let url = c.url(&format!("/admin/originals/{id}/audio.wav"));
    let mut res = c.agent.get(&url).call().unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert_eq!(res.headers().get("cache-control").unwrap(), "private, no-store");
    assert_eq!(res.headers().get("content-disposition").unwrap(), "attachment");
    let body = res.body_mut().with_config().limit(64 << 20).read_to_vec().unwrap();
    assert_eq!(body, std::fs::read(&wav).unwrap());
    let mut res = c.agent.get(&url).header("range", "bytes=10-19").call().unwrap();
    assert_eq!(res.status().as_u16(), 206);
    assert_eq!(res.body_mut().read_to_vec().unwrap(), std::fs::read(&wav).unwrap()[10..20].to_vec());
    // 原本のフォルダの外（DB）には出られない
    assert_eq!(c.json("GET", "/admin/originals/%2e%2e/fieldrec.sqlite3", None).0, 404);

    // 自動に戻す（型もおすすめの「残す」に戻る）
    let rev = rec["rev"].as_i64().unwrap();
    assert_eq!(c.json("PUT", &plan_url, Some(json!({"rev": rev, "plan": {}}))).0, 200);
    let rec = c.wait_status(&id, "ready");
    assert_eq!(rec["mastering"]["source"], "original", "{rec}");
    assert_eq!(rec["mastering"]["plan"]["profile"], "keep", "{rec}");
}

#[test]
fn rejects_files_that_are_not_audio() {
    let tmp = tempfile::tempdir().unwrap();
    let addr = serve(settings(tmp.path(), &[("FIELDREC_DEV_NO_AUTH", "1")]), None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    let uid = "4f8fad5b-d9cb-469f-a165-70867728950e";
    assert_eq!(c.put(uid, 0, b"not audio at all").0, 200);
    let (status, err) = c.json(
        "POST",
        "/admin/api/recordings",
        Some(json!({"title": "x", "sources": ["radio"], "recorded_on": "2026-12-01", "lat": 1, "lon": 2,
                    "audio": {"upload": uid, "name": "x.wav"}})),
    );
    assert_eq!(status, 400, "{err}");
    // FIELDREC_SERVE_PUBLIC が無ければ、公開ディレクトリは出さない
    assert_eq!(c.json("GET", "/", None).0, 404);
    // UUID でない ID は受けない
    assert_eq!(c.put("not-a-uuid", 0, b"x").0, 400);
}

/// openssl で RSA の鍵を作る（PKCS#1 の DER）。
fn rsa_key(dir: &Path) -> Option<Vec<u8>> {
    let pem = dir.join("k.pem");
    let der = dir.join("k.der");
    let ok = Command::new("openssl")
        .args(["genrsa", "-traditional", "-out"])
        .arg(&pem)
        .arg("2048")
        .output()
        .ok()?;
    if !ok.status.success() {
        return None;
    }
    let ok = Command::new("openssl")
        .args(["rsa", "-traditional", "-outform", "DER", "-in"])
        .arg(&pem)
        .arg("-out")
        .arg(&der)
        .output()
        .ok()?;
    ok.status.success().then(|| std::fs::read(der).ok()).flatten()
}

#[test]
fn admin_requires_a_valid_access_token() {
    use jsonwebtoken::jwk::{Jwk, JwkSet};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    // 認証の設定が無ければ管理画面を開かない
    let tmp = tempfile::tempdir().unwrap();
    let addr = serve(settings(&tmp.path().join("a"), &[]), None);
    let c = Client { base: format!("http://{addr}"), agent: agent() };
    assert_eq!(c.json("GET", "/admin/api/definitions", None).0, 503);
    assert_eq!(c.json("GET", "/admin/preview/data/recordings.json", None).0, 503);
    assert_eq!(c.json("GET", "/admin/originals/20261215-aaaaaa/audio.wav", None).0, 503);
    // 本体を読まずに断るので、接続を閉じると知らせる（知らせないと、次の要求が閉じられた接続に乗って切れる）
    for rest in ["audio", "photos"] {
        let url = c.url(&format!("/admin/api/recordings/20261215-aaaaaa/{rest}"));
        let res = c.agent.post(&url).send_json(json!({})).unwrap();
        assert_eq!((res.status().as_u16(), connection(&res).as_deref()), (503, Some("close")));
    }
    // 見張り用の /healthz だけは認証なしで答える
    assert_eq!(c.json("GET", "/healthz", None).0, 200);

    let Some(der) = rsa_key(tmp.path()) else {
        eprintln!("openssl が無いので JWT の確認は飛ばす");
        return;
    };
    let key = EncodingKey::from_rsa_der(&der);
    let mut jwk = Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap();
    jwk.common.key_id = Some("k1".into());
    let issuer = "https://example.cloudflareaccess.com";
    let verifier = AccessVerifier::with_keys(issuer, "aud-1", JwkSet { keys: vec![jwk] });
    let addr = serve(settings(&tmp.path().join("b"), &[]), Some(Arc::new(verifier)));
    let c = Client { base: format!("http://{addr}"), agent: agent() };

    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 600;
    let token = |aud: &str| {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some("k1".into());
        let claims = json!({"aud": [aud], "iss": issuer, "exp": exp, "email": "me@example.com"});
        encode(&h, &claims, &key).unwrap()
    };
    // 状態と Connection ヘッダー。断る応答だけが接続を閉じる
    let get = |name: &str, value: &str| {
        let res = c.agent.get(c.url("/admin/api/definitions")).header(name, value).call().unwrap();
        (res.status().as_u16(), connection(&res))
    };
    let close = Some("close".to_string());
    let res = c.agent.get(c.url("/admin/api/definitions")).call().unwrap();
    assert_eq!((res.status().as_u16(), connection(&res)), (401, close.clone()));
    assert_eq!(c.json("GET", "/admin/originals/20261215-aaaaaa/audio.wav", None).0, 401);
    assert_eq!(get("cf-access-jwt-assertion", &token("aud-1")), (200, None));
    assert_eq!(get("cookie", &format!("a=b; CF_Authorization={}", token("aud-1"))), (200, None));
    assert_eq!(get("cf-access-jwt-assertion", &token("other-app")), (403, close.clone()));
    assert_eq!(get("cf-access-jwt-assertion", "garbage"), (403, close));
}
