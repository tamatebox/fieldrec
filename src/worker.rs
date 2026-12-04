//! アップロード後のマスタリングを 1 件ずつ順に行うスレッド。
//!
//! 測る（analysis）→ 決める（plan）→ 作る・確かめる（mastering）。自分のマスターを使うときは、
//! MP3 にするだけ（mastering::render_master）。作った MP3 は一時ファイルに書き、
//! rev が始めたときのままであることを DB の書き込みロックの中で確かめてから、公開の MP3 と置き換える。
//! 途中でやり直しが積まれたら（rev が変わったら）、次の段に進まずにやめる。

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use rusqlite::TransactionBehavior;
use serde_json::{Value, json};

use crate::analysis;
use crate::config::Settings;
use crate::db::{self, Recording};
use crate::mastering::{self, CANCELLED};
use crate::plan;
use crate::profiles;
use crate::publish::{Publisher, audio_rel};

pub fn start(settings: Arc<Settings>, publisher: Arc<Publisher>) -> (Sender<String>, JoinHandle<()>) {
    let (tx, rx) = channel::<String>();
    // 途中で止まったものをやり直す
    if let Ok(conn) = db::open(&settings.db_path())
        && let Ok(recs) = db::list(&conn, Some(db::PROCESSING))
    {
        for r in recs {
            let _ = tx.send(r.id);
        }
    }
    let handle = std::thread::Builder::new()
        .name("fieldrec-worker".into())
        .spawn(move || run(rx, &settings, &publisher))
        .expect("処理のスレッドを起動できません");
    (tx, handle)
}

fn run(rx: Receiver<String>, settings: &Settings, publisher: &Publisher) {
    // 送り手がすべて無くなったら終わる
    while let Ok(id) = rx.recv() {
        if let Err(e) = process(settings, publisher, &id) {
            eprintln!("処理に失敗した: {id}: {e}");
        }
    }
}

/// 原本から MP3 を作る。（出力の長さ、受領書）を返す。
fn master_original(
    settings: &Settings,
    rec: &Recording,
    tmp: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(f64, Value), String> {
    // 待ちの録音は処理に回らない（db::start_if_ready）。念のため、音声の無いものは作らない
    if !rec.has_audio() {
        return Err("音声がまだありません".into());
    }
    let src = settings.originals_dir.join(&rec.id).join(&rec.audio_file);
    let pr = mastering::probe(&src)?;
    let analysis = match &rec.analysis {
        Some(a) => a.clone(),
        None => {
            let a = analysis::analyze(&src, &pr)?;
            let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
            db::set_analysis(&conn, &rec.id, &a).map_err(|e| e.to_string())?;
            a
        }
    };
    if cancelled() {
        return Err(CANCELLED.into());
    }
    let plan = plan::decide(profiles::recommend(&rec.sources, &rec.details), analysis.duration, &rec.plan)?;
    let mut receipt = mastering::render(&src, tmp, &plan, &pr, analysis.duration, cancelled)?;
    let suggestion = if plan.profile.preset.find_handling_noise { plan::suggest(&analysis) } else { None };
    receipt["suggestion"] = json!(suggestion);
    let length = analysis.duration - plan.trim_start - plan.trim_end;
    let duration = receipt["output"]["duration"].as_f64().unwrap_or(length);
    Ok((duration, receipt))
}

/// いちばん新しい自分のマスターから、音に手を入れずに MP3 を作る。
fn master_own(
    settings: &Settings,
    rec: &Recording,
    tmp: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(f64, Value), String> {
    let m = rec.masters.last().ok_or("自分のマスターがありません")?;
    let src = settings.originals_dir.join(&rec.id).join(&m.file);
    let pr = mastering::probe(&src)?;
    let receipt = mastering::render_master(&src, tmp, &m.file, &pr, cancelled)?;
    let duration = receipt["output"]["duration"].as_f64().unwrap_or(pr.duration);
    Ok((duration, receipt))
}

pub fn process(settings: &Settings, publisher: &Publisher, id: &str) -> Result<(), String> {
    let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
    let Some(rec) = db::get(&conn, id).map_err(|e| e.to_string())? else { return Ok(()) };
    if rec.status != db::PROCESSING {
        return Ok(());
    }
    drop(conn);
    let rev = rec.rev;
    eprintln!("処理を始める: {id}（rev {rev}）");

    let dst = settings.public_dir.join(audio_rel(id));
    let tmp = dst.with_extension("mp3.tmp");
    // 録音が消された、または別のやり直しが積まれた
    let cancelled = || {
        db::open(&settings.db_path()).and_then(|c| db::rev(&c, id)).map(|r| r != Some(rev)).unwrap_or(false)
    };
    let result = if rec.plan.use_master {
        master_own(settings, &rec, &tmp, &cancelled)
    } else {
        master_original(settings, &rec, &tmp, &cancelled)
    };

    let outcome = result.and_then(|(duration, receipt)| {
        let mut conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
        Ok(replace_public(&mut conn, id, rev, &tmp, &dst, duration, &receipt)?.then_some(receipt))
    });
    match outcome {
        Ok(Some(receipt)) => {
            eprintln!("処理が終わった: {id}（ゲイン {:+.1} dB）", receipt["gain_db"].as_f64().unwrap_or(0.0));
            publisher.rebuild();
            Ok(())
        }
        Ok(None) => {
            // 消されたか、やり直しが積まれた。公開の MP3 には触らない
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if e == CANCELLED {
                return Ok(());
            }
            // 置き換えの失敗もここに来る。処理中のまま残すと、やり直す（requeue）も効かなくなる
            let msg: String = e.chars().take(1000).collect();
            let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
            if !db::set_failed(&conn, id, rev, &msg).map_err(|e| e.to_string())? {
                return Ok(());
            }
            Err(msg)
        }
    }
}

/// 書き込みロックの中で rev を確かめてから、公開の MP3 を tmp と置き換える。置き換えたら true、
/// 消されたかやり直しが積まれていたら false（何も変えない）。ロックの間は、画面からの書き込みは待つ。
/// DB に書いてからファイルを置き換え、最後に確定する。置き換えに失敗したら DB の書き込みも戻る。
/// 確定（commit）だけが失敗すると、MP3 は新しく DB は前のままになる（ロックを持った後なので、ディスクの故障くらい）。
fn replace_public(
    conn: &mut rusqlite::Connection,
    id: &str,
    rev: i64,
    tmp: &Path,
    dst: &Path,
    duration: f64,
    receipt: &Value,
) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    let current = db::get(&tx, id).map_err(|e| e.to_string())?;
    if !current.is_some_and(|c| c.rev == rev && c.status == db::PROCESSING) {
        return Ok(false);
    }
    db::set_ready(&tx, id, rev, duration, receipt).map_err(|e| e.to_string())?;
    std::fs::rename(tmp, dst).map_err(|e| format!("公開の MP3 を置き換えられません: {e}"))?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_replacement_leaves_the_database_as_it_was() {
        let (dir, mut conn, rec) = db::tests::setup();
        let tmp = dir.path().join("x.mp3.tmp");
        std::fs::write(&tmp, b"mp3").unwrap();
        // 置き場所が無いので rename が失敗する。set_ready は戻り、処理中のまま（呼び手が失敗を書く）
        let dst = dir.path().join("missing").join("x.mp3");
        assert!(replace_public(&mut conn, &rec.id, 0, &tmp, &dst, 5.0, &json!({})).is_err());
        let now = db::get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (db::PROCESSING, None));
        assert!(db::set_failed(&conn, &rec.id, 0, "x").unwrap());
        // rev が変わっていたら、何も変えずに false
        let dst = dir.path().join("x.mp3");
        assert!(db::requeue(&conn, &rec.id).unwrap());
        assert!(!replace_public(&mut conn, &rec.id, 0, &tmp, &dst, 5.0, &json!({})).unwrap());
        assert!(tmp.exists() && !dst.exists());
        // rev が合えば置き換えて公開する
        assert!(replace_public(&mut conn, &rec.id, 1, &tmp, &dst, 5.0, &json!({})).unwrap());
        let now = db::get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (db::READY, Some(1)));
        assert!(!tmp.exists() && dst.exists());
    }
}
