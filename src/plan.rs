//! 録音ごとの処理を決める（純粋な関数）。マスタリングの型（profiles.rs。選んでいなければおすすめの型）の
//! 既定に管理画面での上書き（Overrides）を重ね、測った値（analysis.rs）から頭と終わりを切る候補を出す。
//! ここでは何も測らず、何も作らない。
//!
//! 頭と終わりは、今は候補を出すだけで、自動では切らない。実録音 41 本で試したところ、風や低い音が
//! 続く録音でも条件を満たしてしまうものがあった（2026-12-04）。切るかどうかは聴いて決める。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::analysis::{Analysis, EDGE_S, FRAME_S};
use crate::profiles::{self, Comp, Profile};

/// 切る候補の余白（秒）。最後の山の後ろ（終わりは最初の山の前）にこれだけ足す
pub const TRIM_MARGIN: f64 = 0.3;
/// 操作音らしさを見る短い窓（秒）。この窓と EDGE_S の窓で同じ位置になれば、山は端に固まっている
const NEAR_S: f64 = 3.0;
/// 本体の山（フレーム数）が毎分これ以上なら、風や低い音が続いている
const BODY_RATE_MAX: f64 = 5.0;
/// これより短い録音では、操作音らしいとは言わない（頭と終わりの窓が本体を覆ってしまう）
const LIKELY_MIN_S: f64 = 30.0;
/// 切った後に残す長さの下限（秒）
const MIN_LEFT_S: f64 = 1.0;
/// 管理画面で入れられる値の範囲
pub const TRIM_MAX_S: f64 = 600.0;
pub const TARGET_RANGE: (f64, f64) = (-40.0, -10.0);
pub const LIMIT_MAX_DB: f64 = 40.0;

fn is_false(b: &bool) -> bool {
    !*b
}

/// 管理画面での上書き。None は型の既定に従う。trim の 0 は「切らない」。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overrides {
    /// 原本からではなく、いちばん新しい自分のマスターから MP3 を作る（音には手を入れない）
    #[serde(skip_serializing_if = "is_false")]
    pub use_master: bool,
    /// マスタリングの型（profiles.rs のキー）。None はおすすめの型（分類を直すと、おすすめに合わせて変わる）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// 頭を切る長さ（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_start: Option<f64>,
    /// 終わりを切る長さ（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_end: Option<f64>,
    /// 目標の音量（LUFS）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_lufs: Option<f64>,
    /// リミッターで削ってよい量の上限（dB）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_limit_db: Option<f64>,
}

impl Overrides {
    /// 範囲の検査。録音の長さとの比べは decide が行う（長さは測ってから分かる）。
    pub fn validate(&self) -> Result<(), String> {
        if self.profile.as_deref().is_some_and(|p| profiles::get(p).is_none()) {
            return Err("マスタリングの型にありません".into());
        }
        let finite = |x: Option<f64>| x.is_none_or(f64::is_finite);
        if ![self.trim_start, self.trim_end, self.target_lufs, self.max_limit_db].into_iter().all(finite) {
            return Err("数で入れてください".into());
        }
        for (v, label) in [(self.trim_start, "頭を切る長さ"), (self.trim_end, "終わりを切る長さ")]
        {
            if v.is_some_and(|t| !(0.0..=TRIM_MAX_S).contains(&t)) {
                return Err(format!("{label}は 0〜{TRIM_MAX_S} 秒です"));
            }
        }
        if self.target_lufs.is_some_and(|t| !(TARGET_RANGE.0..=TARGET_RANGE.1).contains(&t)) {
            return Err(format!("目標の音量は {}〜{} LUFS です", TARGET_RANGE.0, TARGET_RANGE.1));
        }
        if self.max_limit_db.is_some_and(|t| !(0.0..=LIMIT_MAX_DB).contains(&t)) {
            return Err(format!("リミッターで削ってよい量は 0〜{LIMIT_MAX_DB} dB です"));
        }
        Ok(())
    }
}

/// 実際に使う値。
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub profile: &'static Profile,
    pub trim_start: f64,
    pub trim_end: f64,
    pub highpass_hz: u32,
    pub lowpass_hz: u32,
    pub comp: Option<Comp>,
    pub target_lufs: f64,
    pub max_gain_db: f64,
    pub max_limit_db: Option<f64>,
}

impl Plan {
    pub fn to_json(&self) -> Value {
        json!({
            "profile": self.profile.key,
            "trim_start": self.trim_start,
            "trim_end": self.trim_end,
            "highpass_hz": self.highpass_hz,
            "lowpass_hz": self.lowpass_hz,
            "comp": self.comp.map(|c| json!({"threshold_db": c.threshold_db, "ratio": c.ratio})),
            "target_lufs": self.target_lufs,
            "max_gain_db": self.max_gain_db,
            "max_limit_db": self.max_limit_db,
        })
    }
}

/// 使う型：上書きで選んだ型、選んでいなければおすすめの型。
pub fn choose(recommended: &'static Profile, ov: &Overrides) -> &'static Profile {
    ov.profile.as_deref().and_then(profiles::get).unwrap_or(recommended)
}

/// 型の既定に上書きを重ねる。recommended はおすすめの型（profiles::recommend）、duration は原本の長さ（秒）。
pub fn decide(recommended: &'static Profile, duration: f64, ov: &Overrides) -> Result<Plan, String> {
    ov.validate()?;
    let profile = choose(recommended, ov);
    let preset = &profile.preset;
    let trim_start = ov.trim_start.unwrap_or(0.0);
    let trim_end = ov.trim_end.unwrap_or(0.0);
    // 切らないときは比べない（1 秒より短い録音も、切らなければそのまま作る）
    if (trim_start > 0.0 || trim_end > 0.0) && trim_start + trim_end > duration - MIN_LEFT_S {
        return Err(format!(
            "切る長さ（頭 {trim_start} 秒・終わり {trim_end} 秒）が、録音（{duration:.1} 秒）に対して長すぎます"
        ));
    }
    Ok(Plan {
        profile,
        trim_start,
        trim_end,
        highpass_hz: preset.highpass_hz,
        lowpass_hz: preset.lowpass_hz,
        comp: preset.comp,
        target_lufs: ov.target_lufs.unwrap_or(preset.target_lufs),
        max_gain_db: preset.max_gain_db,
        max_limit_db: ov.max_limit_db.or(preset.max_limit_db),
    })
}

/// 頭と終わりを切る候補。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    /// 頭を切る長さの候補（秒）
    pub trim_start: Option<f64>,
    /// 終わりを切る長さの候補（秒）
    pub trim_end: Option<f64>,
    /// 山が端の 3 秒以内に固まり、本体には少ない（操作音らしい）
    pub likely: bool,
    /// 本体の山のフレーム数（毎分）。10 秒より短い録音には本体が無いので None
    pub body_per_min: Option<f64>,
    pub note: String,
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// 頭から window 秒までの最後の山の後ろ（＋余白）。山が無ければ None。
fn head_cut(a: &Analysis, window: f64) -> Option<f64> {
    let last = a.head.iter().copied().filter(|&t| t < window).reduce(f64::max)?;
    Some(round2(last + FRAME_S + TRIM_MARGIN))
}

/// 終わりから window 秒までの最初の山の前（－余白）から、終わりまでの長さ。山が無ければ None。
fn tail_cut(a: &Analysis, window: f64) -> Option<f64> {
    let first = a.tail.iter().copied().filter(|&t| t > a.duration - window).reduce(f64::min)?;
    Some(round2(a.duration - (first - TRIM_MARGIN)))
}

/// 頭と終わりの 20Hz 以下の山から、切る候補を出す。山が無ければ None。
/// 候補どおりに切ると 1 秒も残らない（短い録音）ときは、切る長さは出さず、山があることだけ伝える。
pub fn suggest(a: &Analysis) -> Option<Suggestion> {
    let mut start = head_cut(a, EDGE_S);
    let mut end = tail_cut(a, EDGE_S);
    if start.is_none() && end.is_none() {
        return None;
    }
    // 端ごとに、3 秒の窓でも同じ位置か（3〜5 秒に山が無く、山は端に固まっている）
    let near =
        (start.is_none() || head_cut(a, NEAR_S) == start) && (end.is_none() || tail_cut(a, NEAR_S) == end);
    // 10 秒より短い録音は頭と終わりの窓で埋まり、本体が無い（30 秒より短いので、操作音らしいとも言わない）
    let body_min = (a.duration - 2.0 * EDGE_S) / 60.0;
    let body_per_min = (body_min > 0.0).then(|| round2(a.mid as f64 / body_min));
    let busy_body = body_per_min.filter(|&r| r >= BODY_RATE_MAX);
    let fits = start.unwrap_or(0.0) + end.unwrap_or(0.0) <= a.duration - MIN_LEFT_S;
    let likely = near && body_per_min.is_some() && busy_body.is_none() && a.duration >= LIKELY_MIN_S && fits;
    let mut why = Vec::new();
    if !near {
        why.push("端から 3〜5 秒の所にも山がある".to_string());
    }
    if let Some(r) = busy_body {
        why.push(format!("本体にも山が多い（毎分 {r} 回）。風や低い音が続いているのかもしれない"));
    }
    if a.duration < LIKELY_MIN_S {
        why.push(format!("{LIKELY_MIN_S} 秒より短い"));
    }
    if !fits {
        why.push(format!("山の位置で切ると {MIN_LEFT_S} 秒も残らないので、切る長さは出さない"));
        (start, end) = (None, None);
    }
    let note = if likely {
        format!(
            "頭と終わりの 3 秒以内に、20Hz 以下の大きな山がある。録り始めと止めるときの操作音らしい（本体は毎分 {} 回）。聴いて確かめてから切る",
            body_per_min.unwrap_or_default()
        )
    } else {
        format!(
            "頭か終わりに 20Hz 以下の大きな山があるが、操作音とは言い切れない：{}。聴いて決める",
            why.join("、")
        )
    };
    Some(Suggestion { trim_start: start, trim_end: end, likely, body_per_min, note })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::VERSION;
    use crate::profiles::{EVEN, KEEP, RECEIVED};

    fn analysis(duration: f64, head: &[f64], tail: &[f64], mid: u32) -> Analysis {
        Analysis { version: VERSION, duration, head: head.to_vec(), tail: tail.to_vec(), mid }
    }

    #[test]
    fn defaults_come_from_the_profile_and_overrides_win() {
        let keep = profiles::get(KEEP).unwrap();
        let p = decide(keep, 120.0, &Overrides::default()).unwrap();
        assert_eq!((p.trim_start, p.trim_end, p.target_lufs, p.max_limit_db), (0.0, 0.0, -20.0, None));
        assert_eq!((p.profile.key, p.highpass_hz), (KEEP, keep.preset.highpass_hz));
        let ov = Overrides {
            use_master: false,
            profile: None,
            trim_start: Some(1.3),
            trim_end: Some(2.0),
            target_lufs: Some(-24.0),
            max_limit_db: Some(3.0),
        };
        let p = decide(keep, 120.0, &ov).unwrap();
        assert_eq!((p.trim_start, p.trim_end, p.target_lufs, p.max_limit_db), (1.3, 2.0, -24.0, Some(3.0)));
        // 型を選べば、おすすめの型ではなくそちらの既定。目標の上書きは型を変えても勝つ
        let p = decide(keep, 120.0, &Overrides { profile: Some(EVEN.into()), ..Default::default() }).unwrap();
        assert_eq!((p.profile.key, p.target_lufs, p.comp.is_some()), (EVEN, -16.0, true));
        let ov = Overrides { profile: Some(RECEIVED.into()), target_lufs: Some(-18.0), ..Default::default() };
        let p = decide(keep, 120.0, &ov).unwrap();
        assert_eq!((p.profile.key, p.target_lufs, p.lowpass_hz), (RECEIVED, -18.0, 12000));
        assert_eq!(p.to_json()["profile"], RECEIVED);
    }

    #[test]
    fn overrides_are_checked() {
        let keep = profiles::get(KEEP).unwrap();
        let bad = |ov: Overrides| decide(keep, 60.0, &ov).is_err();
        assert!(bad(Overrides { profile: Some("nature".into()), ..Default::default() }));
        assert!(bad(Overrides { trim_start: Some(-1.0), ..Default::default() }));
        assert!(bad(Overrides { trim_end: Some(f64::NAN), ..Default::default() }));
        assert!(bad(Overrides { target_lufs: Some(-5.0), ..Default::default() }));
        assert!(bad(Overrides { max_limit_db: Some(41.0), ..Default::default() }));
        // 残りが 1 秒未満になるほどは切れない
        assert!(bad(Overrides { trim_start: Some(30.0), trim_end: Some(29.5), ..Default::default() }));
        assert!(!bad(Overrides { trim_start: Some(30.0), trim_end: Some(29.0), ..Default::default() }));
        // 1 秒より短い録音も、切らなければ作れる（既定に戻す・自分のマスターに切り替えるも断らない）
        assert!(decide(keep, 0.5, &Overrides::default()).is_ok());
        assert!(decide(keep, 0.5, &Overrides { use_master: true, ..Default::default() }).is_ok());
        assert!(decide(keep, 0.5, &Overrides { trim_start: Some(0.1), ..Default::default() }).is_err());
        // 保存した形から読める（無い項目は既定）
        let ov: Overrides = serde_json::from_str(r#"{"trim_start": 0.5}"#).unwrap();
        assert_eq!(ov, Overrides { trim_start: Some(0.5), ..Default::default() });
        assert_eq!(serde_json::to_string(&Overrides::default()).unwrap(), "{}");
        let ov: Overrides = serde_json::from_str(r#"{"use_master": true, "profile": "even"}"#).unwrap();
        assert!(ov.use_master && ov.profile.as_deref() == Some(EVEN));
    }

    #[test]
    fn handling_noise_at_both_ends_is_likely() {
        // 沖縄の雨に近い形：頭 0.1〜0.2 秒、終わりの 2 秒手前に山、本体は少ない
        let a = analysis(1740.0, &[0.1, 0.2], &[1738.1, 1739.0], 20);
        let s = suggest(&a).unwrap();
        assert_eq!((s.trim_start, s.trim_end), (Some(0.6), Some(2.2)));
        assert!(s.likely, "{s:?}");
    }

    #[test]
    fn peaks_spread_beyond_three_seconds_are_not_likely() {
        // 3〜5 秒にも山がある（風が続く録音で見た形）。候補は 5 秒の窓の位置
        let a = analysis(300.0, &[1.8, 2.7, 4.4], &[], 2);
        let s = suggest(&a).unwrap();
        assert_eq!((s.trim_start, s.trim_end), (Some(4.8), None));
        assert!(!s.likely);
        assert!(s.note.contains("3〜5 秒"), "{}", s.note);
    }

    #[test]
    fn a_busy_body_or_a_short_recording_is_not_likely() {
        // 本体の山が毎分 5 回以上（太鼓や風）
        let s = suggest(&analysis(130.0, &[0.5], &[], 10)).unwrap();
        assert!(!s.likely && s.body_per_min == Some(5.0), "{s:?}");
        // 30 秒より短い
        let s = suggest(&analysis(20.0, &[0.5], &[], 0)).unwrap();
        assert!(!s.likely);
        // 山が無ければ候補も無い
        assert!(suggest(&analysis(60.0, &[], &[], 3)).is_none());
    }

    #[test]
    fn a_recording_shorter_than_ten_seconds_has_no_body() {
        // 本体が無いので、毎分の数は出さず、「本体にも山が多い」とも言わない
        let s = suggest(&analysis(8.0, &[0.2], &[], 0)).unwrap();
        assert_eq!((s.trim_start, s.body_per_min, s.likely), (Some(0.6), None, false));
        assert!(!s.note.contains("本体") && !s.note.contains("inf"), "{}", s.note);
        // 候補どおりに切ると 1 秒も残らないなら、切る長さは出さない（保存で断られる値を入れさせない）
        let s = suggest(&analysis(6.0, &[4.0], &[5.5], 0)).unwrap();
        assert_eq!((s.trim_start, s.trim_end, s.likely), (None, None, false), "{s:?}");
        assert!(s.note.contains("残らない"), "{}", s.note);
    }
}
