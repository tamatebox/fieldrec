//! アップロード後のマスタリングを 1 件ずつ順に行うスレッド。
//!
//! 測る（analysis）→ 決める（plan）→ 作る・確かめる（mastering）。仕上げ版を使うときは、
//! MP3 にするだけ（mastering::render_master）。作った MP3 は一時ファイルに書き、
//! rev が始めたときのままであることを DB の書き込みロックの中で確かめてから、公開の MP3 と置き換える。
//! 途中でやり直しが積まれたら（rev が変わったら）、次の段に進まずにやめる。
//!
//! 公開した録音には、録ったままの MP3（raw。公開ページの「Original」）も 1 回だけ作る。原本は変わらないので、
//! マスタリングをやり直しても作り直さない。起動したときは、一度でも公開した録音（公開をやめたものも）で raw の無いものの分を作る。
//!
//! 公開をやめた録音（hidden）の MP3 は publish::unlisted_dir に置く。置く場所は、置き換える直前に
//! 書き込みロックの中で決める（作っている間に公開をやめたり戻したりしても、今の場所に置く）。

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
use crate::publish::{Publisher, audio_rel, files_dir, move_replacing, raw_rel, tmp_for};

pub fn start(settings: Arc<Settings>, publisher: Arc<Publisher>) -> (Sender<String>, JoinHandle<()>) {
    let (tx, rx) = channel::<String>();
    // 途中で止まったものをやり直し、一度でも MP3 ができて raw の無いもの（公開をやめたものも）は raw を作る
    if let Ok(conn) = db::open(&settings.db_path()) {
        let all = db::list(&conn, None).unwrap_or_default();
        let mut ids: Vec<String> =
            all.iter().filter(|r| r.status == db::PROCESSING).map(|r| r.id.clone()).collect();
        for r in all {
            if r.published_rev.is_some() && !has_raw(&settings, &r) && !ids.contains(&r.id) {
                ids.push(r.id);
            }
        }
        for id in ids {
            let _ = tx.send(id);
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

/// いちばん新しい仕上げ版から、音に手を入れずに MP3 を作る。
fn master_own(
    settings: &Settings,
    rec: &Recording,
    tmp: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(f64, Value), String> {
    let m = rec.masters.last().ok_or("仕上げ版がありません")?;
    let src = settings.originals_dir.join(&rec.id).join(&m.file);
    let pr = mastering::probe(&src)?;
    let receipt = mastering::render_master(&src, tmp, &m.file, &pr, cancelled)?;
    let duration = receipt["output"]["duration"].as_f64().unwrap_or(pr.duration);
    Ok((duration, receipt))
}

/// 処理中ならマスタリングし、その後、公開していて raw がまだ無ければ raw を作る。
pub fn process(settings: &Settings, publisher: &Publisher, id: &str) -> Result<(), String> {
    let mastered = master(settings, publisher, id);
    if let Err(e) = make_raw(settings, publisher, id) {
        eprintln!("raw を作れなかった: {id}: {e}");
    }
    mastered
}

/// raw がもうあるか（公開をやめる・戻すの間にも見落とさないよう、両方の場所を見る）
fn has_raw(settings: &Settings, rec: &Recording) -> bool {
    [rec.hidden, !rec.hidden].iter().any(|&h| files_dir(settings, h).join(raw_rel(&rec.id)).is_file())
}

/// 録ったままの MP3 を作る。公開していない（一度も MP3 ができていない）録音と、もうあるものは作らない。
/// 置くのは、書き込みロックの中で録音がまだあることを確かめてから（消す処理は、DB から消した後に公開のファイルを消す）。
fn make_raw(settings: &Settings, publisher: &Publisher, id: &str) -> Result<(), String> {
    let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
    let Some(rec) = db::get(&conn, id).map_err(|e| e.to_string())? else { return Ok(()) };
    drop(conn);
    if rec.published_rev.is_none() || !rec.has_audio() || has_raw(settings, &rec) {
        return Ok(());
    }
    let src = settings.originals_dir.join(id).join(&rec.audio_file);
    // 作りかけは、始めたときの置き場所に、推し量れない名前で書く（publish::tmp_for）
    let tmp = tmp_for(&files_dir(settings, rec.hidden).join(raw_rel(id)));
    let gone =
        || db::open(&settings.db_path()).and_then(|c| db::rev(&c, id)).map(|r| r.is_none()).unwrap_or(false);
    let made = mastering::probe(&src).and_then(|pr| mastering::render_raw(&src, &tmp, &pr, &gone)).and_then(
        |gain| {
            let mut conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
            Ok(place_raw(&mut conn, settings, id, &tmp)?.then_some(gain))
        },
    );
    match made {
        Ok(Some(gain)) => {
            eprintln!("raw を作った: {id}（{gain:+.1} dB）");
            publisher.rebuild();
            Ok(())
        }
        Ok(None) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if e == CANCELLED { Ok(()) } else { Err(e) }
        }
    }
}

/// 書き込みロックの中で録音がまだあることを確かめてから、raw を tmp から今の置き場所に置く。
/// 置いたら true、消されていたら false（何も変えない）。
fn place_raw(
    conn: &mut rusqlite::Connection,
    settings: &Settings,
    id: &str,
    tmp: &Path,
) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    let Some(rec) = db::get(&tx, id).map_err(|e| e.to_string())? else { return Ok(false) };
    let dst = files_dir(settings, rec.hidden).join(raw_rel(id));
    move_replacing(tmp, &dst).map_err(|e| format!("raw の MP3 を置けません: {e}"))?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

fn master(settings: &Settings, publisher: &Publisher, id: &str) -> Result<(), String> {
    let conn = db::open(&settings.db_path()).map_err(|e| e.to_string())?;
    let Some(rec) = db::get(&conn, id).map_err(|e| e.to_string())? else { return Ok(()) };
    if rec.status != db::PROCESSING {
        return Ok(());
    }
    drop(conn);
    let rev = rec.rev;
    eprintln!("処理を始める: {id}（rev {rev}）");

    // 作りかけは、始めたときの置き場所に、推し量れない名前で書く（publish::tmp_for）
    let tmp = tmp_for(&files_dir(settings, rec.hidden).join(audio_rel(id)));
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
        Ok(replace_public(&mut conn, settings, id, rev, &tmp, duration, &receipt)?.then_some(receipt))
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

/// 書き込みロックの中で rev を確かめてから、公開の MP3（公開をやめていれば unlisted_dir のもの）を
/// tmp と置き換える。置き換えたら true、
/// 消されたかやり直しが積まれていたら false（何も変えない）。ロックの間は、画面からの書き込みは待つ。
/// DB に書いてからファイルを置き換え、最後に確定する。置き換えに失敗したら DB の書き込みも戻る。
/// 確定（commit）だけが失敗すると、MP3 は新しく DB は前のままになる（ロックを持った後なので、ディスクの故障くらい）。
fn replace_public(
    conn: &mut rusqlite::Connection,
    settings: &Settings,
    id: &str,
    rev: i64,
    tmp: &Path,
    duration: f64,
    receipt: &Value,
) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    let Some(current) = db::get(&tx, id).map_err(|e| e.to_string())? else { return Ok(false) };
    if current.rev != rev || current.status != db::PROCESSING {
        return Ok(false);
    }
    db::set_ready(&tx, id, rev, duration, receipt).map_err(|e| e.to_string())?;
    let dst = files_dir(settings, current.hidden).join(audio_rel(id));
    move_replacing(tmp, &dst).map_err(|e| format!("公開の MP3 を置き換えられません: {e}"))?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// db::tests::setup と同じディレクトリを置き場所にする設定
    fn settings_in(dir: &Path) -> Settings {
        let data = dir.to_string_lossy().into_owned();
        Settings::from_lookup(|k| (k == "FIELDREC_DATA_DIR").then(|| data.clone()))
    }

    #[test]
    fn a_failed_replacement_leaves_the_database_as_it_was() {
        let (dir, mut conn, rec) = db::tests::setup();
        let settings = settings_in(dir.path());
        let tmp = dir.path().join("x.mp3.tmp");
        std::fs::write(&tmp, b"mp3").unwrap();
        // 置き場所が中身のあるディレクトリなので置き換えられない。set_ready は戻り、処理中のまま（呼び手が失敗を書く）
        let dst = settings.public_dir.join(audio_rel(&rec.id));
        std::fs::create_dir_all(dst.join("inside")).unwrap();
        assert!(replace_public(&mut conn, &settings, &rec.id, 0, &tmp, 5.0, &json!({})).is_err());
        let now = db::get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (db::PROCESSING, None));
        assert!(db::set_failed(&conn, &rec.id, 0, "x").unwrap());
        std::fs::remove_dir_all(&dst).unwrap();
        // rev が変わっていたら、何も変えずに false
        assert!(db::requeue(&conn, &rec.id).unwrap());
        assert!(!replace_public(&mut conn, &settings, &rec.id, 0, &tmp, 5.0, &json!({})).unwrap());
        assert!(tmp.exists() && !dst.exists());
        // rev が合えば置き換えて公開する
        assert!(replace_public(&mut conn, &settings, &rec.id, 1, &tmp, 5.0, &json!({})).unwrap());
        let now = db::get(&conn, &rec.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.published_rev), (db::READY, Some(1)));
        assert!(!tmp.exists() && dst.exists());
        // 公開をやめた後に作り直したものは、公開ディレクトリではなく unlisted_dir に置く
        assert!(db::set_hidden(&conn, &rec.id, true).unwrap());
        std::fs::remove_file(&dst).unwrap();
        assert!(db::requeue(&conn, &rec.id).unwrap());
        std::fs::write(&tmp, b"mp3").unwrap();
        assert!(replace_public(&mut conn, &settings, &rec.id, 2, &tmp, 5.0, &json!({})).unwrap());
        assert!(!dst.exists() && files_dir(&settings, true).join(audio_rel(&rec.id)).exists());
    }

    #[test]
    fn raw_is_placed_only_while_the_recording_exists() {
        let (dir, mut conn, rec) = db::tests::setup();
        let settings = settings_in(dir.path());
        let tmp = dir.path().join("x.raw.mp3.tmp");
        let dst = settings.public_dir.join(raw_rel(&rec.id));
        let hidden = files_dir(&settings, true).join(raw_rel(&rec.id));
        std::fs::write(&tmp, b"mp3").unwrap();
        assert!(place_raw(&mut conn, &settings, &rec.id, &tmp).unwrap());
        assert!(!tmp.exists() && dst.exists());
        // 公開をやめた録音のものは unlisted_dir に置く
        std::fs::remove_file(&dst).unwrap();
        assert!(db::set_ready(&conn, &rec.id, 0, 5.0, &json!({})).unwrap());
        assert!(db::set_hidden(&conn, &rec.id, true).unwrap());
        std::fs::write(&tmp, b"mp3").unwrap();
        assert!(place_raw(&mut conn, &settings, &rec.id, &tmp).unwrap());
        assert!(!tmp.exists() && !dst.exists() && hidden.exists());
        let now = db::get(&conn, &rec.id).unwrap().unwrap();
        assert!(has_raw(&settings, &now));
        // 消された録音には置かない（消す処理が公開のファイルを消した後に、残らないように）
        std::fs::write(&tmp, b"mp3").unwrap();
        std::fs::remove_file(&hidden).unwrap();
        db::delete(&conn, &rec.id).unwrap();
        assert!(!place_raw(&mut conn, &settings, &rec.id, &tmp).unwrap());
        assert!(tmp.exists() && !dst.exists() && !hidden.exists());
    }
}
