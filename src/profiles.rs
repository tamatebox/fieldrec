//! マスタリングの型と、録音ごとのおすすめ。
//!
//! 処理を変えるべき違いは 2 つだけと考える：音量の変化を残すか、そろえるか。受信した音かどうか。
//! 型は公開の分類（sources.rs）とは結び付けず、録音ごとに「編集」で選べる。選んでいなければ、
//! 分類と種類から決めたおすすめの型で作る。

use serde_json::{Map, Value};

use crate::sources::{ANTHROPHONY, KIND, RADIO};

/// ルールベースのマスタリングの設定。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    /// 目標の積分ラウドネス（LUFS）
    pub target_lufs: f64,
    /// 上げ幅の上限（dB）。静かな録音のノイズを持ち上げすぎない
    pub max_gain_db: f64,
    /// 低域カット（Hz、0 で無し）
    pub highpass_hz: u32,
    /// 高域カット（Hz、0 で無し）
    pub lowpass_hz: u32,
    /// 軽いコンプ（無しなら None）
    pub comp: Option<Comp>,
    /// リミッターで削ってよい量の上限（dB）。None は上限なし（目標の音量まで上げる）
    pub max_limit_db: Option<f64>,
    /// 頭と終わりの操作音（20Hz 以下の山）を探して、切る候補を出すか。受信の録音には操作音が無い
    pub find_handling_noise: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Comp {
    pub threshold_db: f64,
    pub ratio: f64,
}

#[derive(Debug, PartialEq)]
pub struct Profile {
    pub key: &'static str,
    pub label: &'static str,
    pub preset: Preset,
}

pub const KEEP: &str = "keep";
pub const EVEN: &str = "even";
pub const RECEIVED: &str = "radio";

/// 並び順もこの順。
pub static PROFILES: &[Profile] = &[
    // 静けさと音量の変化を残す：圧縮なし、目標は放送の基準（EBU R128）と同じ -23。
    // 上げ幅は +15dB まで（静かな録音のノイズを持ち上げすぎない。2026-12-18 に聴いて決めた）
    Profile {
        key: KEEP,
        label: "音量の変化を残す",
        preset: Preset {
            target_lufs: -23.0,
            max_gain_db: 15.0,
            highpass_hz: 60,
            lowpass_hz: 0,
            comp: None,
            max_limit_db: None,
            find_handling_noise: true,
        },
    },
    // 近くで録った大きな演奏など、そろえたほうが聴きやすいもの
    Profile {
        key: EVEN,
        label: "音量をそろえる",
        preset: Preset {
            target_lufs: -18.0,
            max_gain_db: 15.0,
            highpass_hz: 30,
            lowpass_hz: 0,
            comp: Some(Comp { threshold_db: -20.0, ratio: 2.0 }),
            max_limit_db: None,
            find_handling_noise: true,
        },
    },
    // 受信した音：帯域を絞り、フェージングをならす
    Profile {
        key: RECEIVED,
        label: "受信音",
        preset: Preset {
            target_lufs: -18.0,
            max_gain_db: 15.0,
            highpass_hz: 80,
            lowpass_hz: 12000,
            comp: Some(Comp { threshold_db: -22.0, ratio: 3.0 }),
            max_limit_db: None,
            find_handling_noise: false,
        },
    },
];

/// 人の種類にこれがあれば、音量をそろえるのをすすめる
pub const EVEN_KINDS: &[&str] = &["演奏", "歌", "踊り", "祭り"];

pub fn get(key: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.key == key)
}

fn profile(key: &str) -> &'static Profile {
    get(key).expect("型の表にある")
}

/// おすすめの型。自動のマスタリングは、型を選んでいなければこれで作る。
/// 主な音がラジオなら受信音。主な音が人で、種類に演奏・歌・踊り・祭りがあればそろえる。ほかは残す。
pub fn recommend(sources: &[String], details: &Map<String, Value>) -> &'static Profile {
    match sources.first().map(String::as_str) {
        Some(RADIO) => profile(RECEIVED),
        Some(ANTHROPHONY) => {
            let kinds = details.get(KIND).and_then(Value::as_array);
            let even = kinds
                .is_some_and(|ks| ks.iter().any(|k| k.as_str().is_some_and(|k| EVEN_KINDS.contains(&k))));
            profile(if even { EVEN } else { KEEP })
        }
        _ => profile(KEEP),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{self, BIOPHONY, GEOPHONY};
    use serde_json::json;

    fn rec(sources: &[&str], details: Value) -> &'static str {
        let s: Vec<String> = sources.iter().map(|x| x.to_string()).collect();
        recommend(&s, details.as_object().unwrap()).key
    }

    #[test]
    fn the_main_source_and_the_kind_decide_the_recommendation() {
        assert_eq!(rec(&[RADIO, ANTHROPHONY], json!({})), RECEIVED);
        assert_eq!(rec(&[ANTHROPHONY], json!({"kind": ["読経・祈り", "祭り"]})), EVEN);
        assert_eq!(rec(&[ANTHROPHONY], json!({"kind": ["話し声"]})), KEEP);
        assert_eq!(rec(&[ANTHROPHONY], json!({})), KEEP);
        // 主な音で決める（ほかに聞こえる音に人やラジオがあっても、残す）
        assert_eq!(rec(&[BIOPHONY, ANTHROPHONY, RADIO], json!({"kind": ["演奏"]})), KEEP);
        assert_eq!(rec(&[GEOPHONY], json!({})), KEEP);
        assert_eq!(rec(&[], json!({})), KEEP);
    }

    #[test]
    fn the_rule_names_existing_choices() {
        // おすすめが読む種類の値は、人の種類の選択肢にある（名前を変えたら、ここで気づく）
        let kind = &sources::definitions()["sources"][ANTHROPHONY]["fields"][0];
        assert_eq!(kind["key"], KIND);
        for k in EVEN_KINDS {
            assert!(kind["options"].as_array().unwrap().contains(&json!(k)), "{k}");
        }
        for key in [KEEP, EVEN, RECEIVED] {
            assert!(get(key).is_some(), "{key}");
        }
        assert!(!get(RECEIVED).unwrap().preset.find_handling_noise);
    }
}
