//! fieldrec：フィールド録音をアップロードし、地球儀の地図から探して聴ける web アプリ。
//!
//! - 管理画面（本人だけ）：録音と写真を分割アップロードし、音の分類・タグ・場所を付ける
//! - 受け取ったら、測って（analysis）、決めて（plan）、マスタリングの型（profiles）のルールで
//!   軽くマスタリングして MP3 にし、作った MP3 を測って確かめる（mastering、ffmpeg）
//! - 公開ページは静的ファイルだけ。サーバーは一覧の JSON を書き直すだけ

pub mod analysis;
pub mod auth;
pub mod config;
pub mod db;
pub mod mastering;
pub mod photos;
pub mod plan;
pub mod profiles;
pub mod publish;
pub mod records;
pub mod sources;
pub mod web;
pub mod worker;

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use axum::Router;

use crate::auth::{AccessVerifier, Verifier};
use crate::config::Settings;
use crate::publish::Publisher;

/// アップロード途中のファイルを消すまでの時間
const STALE_UPLOAD: Duration = Duration::from_secs(3 * 24 * 3600);

fn clean_stale_uploads(settings: &Settings) {
    let Ok(entries) = std::fs::read_dir(&settings.uploads_dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > STALE_UPLOAD);
        if old && path.extension().is_some_and(|x| x == "part") {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// ディレクトリと DB を用意し、公開ディレクトリを書き直し、処理のスレッドを動かして、
/// 窓口（Router）を返す。verifier を渡さなければ、設定から Cloudflare Access の検証を作る。
pub fn build(
    settings: Settings,
    verifier: Option<Arc<dyn Verifier>>,
) -> Result<(Router, JoinHandle<()>), String> {
    settings.ensure_dirs().map_err(|e| format!("ディレクトリを作れません: {e}"))?;
    db::init(&settings.db_path()).map_err(|e| format!("DB を開けません: {e}"))?;
    clean_stale_uploads(&settings);
    let verifier = verifier.or_else(|| {
        (!settings.access_team_domain.is_empty() && !settings.access_aud.is_empty()).then(|| {
            Arc::new(AccessVerifier::new(&settings.access_team_domain, &settings.access_aud))
                as Arc<dyn Verifier>
        })
    });
    let settings = Arc::new(settings);
    let publisher = Arc::new(Publisher::new(settings.clone()));
    publisher.rebuild();
    let (jobs, handle) = worker::start(settings.clone(), publisher.clone());
    let state = web::AppState { settings, publisher, jobs, verifier };
    Ok((web::router(state), handle))
}
