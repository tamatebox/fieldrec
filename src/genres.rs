//! ジャンルごとの選択肢とマスタリングのルール。
//!
//! 選択肢はここだけで決める。管理画面と公開ページは、ここから作った JSON を読む。

use serde_json::{Map, Value, json};

/// ルールベースのマスタリングの設定。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    pub name: &'static str,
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Multi,
    Single,
    Text,
}

#[derive(Debug)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub options: &'static [&'static str],
    /// 入力欄の例（文字の項目だけ）
    pub hint: &'static str,
}

const fn multi(key: &'static str, label: &'static str, options: &'static [&'static str]) -> Field {
    Field { key, label, kind: Kind::Multi, options, hint: "" }
}

const fn single(key: &'static str, label: &'static str, options: &'static [&'static str]) -> Field {
    Field { key, label, kind: Kind::Single, options, hint: "" }
}

const fn text(key: &'static str, label: &'static str, hint: &'static str) -> Field {
    Field { key, label, kind: Kind::Text, options: &[], hint }
}

#[derive(Debug)]
pub struct Genre {
    pub key: &'static str,
    pub label: &'static str,
    pub color: &'static str,
    pub fields: &'static [Field],
    pub preset: Preset,
}

/// 並び順もこの順。
pub static GENRES: &[Genre] = &[
    Genre {
        key: "nature",
        label: "自然",
        color: "#2f8f5b",
        fields: &[
            multi(
                "scene",
                "環境",
                &["森", "里山", "草原", "山", "川・滝", "湖・池・湿地", "海・浜", "田畑", "洞窟", "街・村"],
            ),
            single("time", "時間帯", &["夜明け", "朝", "昼", "夕方", "夜", "深夜"]),
            multi("weather", "天気", &["晴れ", "曇り", "雨", "雪", "霧", "強い風"]),
            multi(
                "sounds",
                "聞こえるもの",
                &["鳥", "虫", "カエル", "動物", "水", "波", "風", "雨", "雷", "人の気配", "乗り物"],
            ),
            text("species", "生き物の名前", "例：ヒグラシ、オオルリ"),
        ],
        // 静けさを残す：圧縮なし、目標は低め
        preset: Preset {
            name: "nature",
            target_lufs: -20.0,
            max_gain_db: 24.0,
            highpass_hz: 60,
            lowpass_hz: 0,
            comp: None,
            max_limit_db: None,
            find_handling_noise: true,
        },
    },
    Genre {
        key: "music",
        label: "音楽・祭り",
        color: "#d0612a",
        fields: &[
            multi("kind", "種類", &["祭り", "演奏", "歌", "踊り", "読経・祈り", "儀式", "路上", "市場"]),
            text("event", "行事・曲名", "例：祇園祭 宵山、ケチャ"),
            text("performer", "演者・団体", "例：鉾町の囃子方"),
            text("instruments", "楽器", "例：鉦、太鼓、笛"),
        ],
        preset: Preset {
            name: "music",
            target_lufs: -16.0,
            max_gain_db: 24.0,
            highpass_hz: 30,
            lowpass_hz: 0,
            comp: Some(Comp { threshold_db: -20.0, ratio: 2.0 }),
            max_limit_db: None,
            find_handling_noise: true,
        },
    },
    Genre {
        key: "radio",
        label: "ラジオ",
        color: "#3b5bdb",
        fields: &[
            single(
                "band",
                "バンド",
                &["中波（AM）", "FM", "短波", "長波", "エアバンド", "アマチュア無線", "その他"],
            ),
            text("frequency", "周波数", "例：9410 kHz、82.5 MHz"),
            text("station", "局名", "例：BBC World Service"),
            text("time_utc", "受信した時刻（UTC）", "例：21:30"),
            text("language", "言語", "例：タイ語"),
            multi(
                "content",
                "内容",
                &["ニュース", "音楽", "トーク", "宗教", "時報・ビーコン", "数字・暗号", "不明"],
            ),
            single("reception", "受信状態", &["良い", "普通", "弱い・混信"]),
            text("receiver", "受信機・アンテナ", "例：Tecsun PL-330、ロッドアンテナ"),
        ],
        preset: Preset {
            name: "radio",
            target_lufs: -16.0,
            max_gain_db: 24.0,
            highpass_hz: 80,
            lowpass_hz: 12000,
            comp: Some(Comp { threshold_db: -22.0, ratio: 3.0 }),
            max_limit_db: None,
            find_handling_noise: false,
        },
    },
];

pub const TEXT_MAX: usize = 200;

pub fn get(key: &str) -> Option<&'static Genre> {
    GENRES.iter().find(|g| g.key == key)
}

/// 画面に渡すジャンルの定義（マスタリングの設定は除く）。
pub fn definitions() -> Value {
    let mut genres = Map::new();
    for g in GENRES {
        let fields: Vec<Value> = g
            .fields
            .iter()
            .map(|f| {
                json!({
                    "key": f.key,
                    "label": f.label,
                    "type": match f.kind { Kind::Multi => "multi", Kind::Single => "single", Kind::Text => "text" },
                    "options": f.options,
                    "hint": f.hint,
                })
            })
            .collect();
        genres.insert(g.key.into(), json!({ "label": g.label, "color": g.color, "fields": fields }));
    }
    json!({ "order": GENRES.iter().map(|g| g.key).collect::<Vec<_>>(), "genres": genres })
}

/// ジャンルの選択肢に沿った値だけを残す。選択肢にない値はエラーにする。
pub fn validate_details(genre: &Genre, details: Option<&Value>) -> Result<Map<String, Value>, String> {
    let empty = Map::new();
    let input = match details {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => return Err("details はオブジェクトで渡してください".into()),
    };
    let mut out = Map::new();
    for f in genre.fields {
        let Some(value) = input.get(f.key) else { continue };
        match (f.kind, value) {
            (_, Value::Null) => {}
            (Kind::Multi, Value::Array(items)) => {
                let mut picked = Vec::new();
                for item in items {
                    let Some(s) = item.as_str() else {
                        return Err(format!("{} は文字のリストで渡してください", f.label));
                    };
                    if !f.options.contains(&s) {
                        return Err(format!("{} の選択肢にありません: {s}", f.label));
                    }
                    picked.push(s);
                }
                // 選択肢の順にそろえ、重複を消す
                let ordered: Vec<&str> = f.options.iter().copied().filter(|o| picked.contains(o)).collect();
                if !ordered.is_empty() {
                    out.insert(f.key.into(), json!(ordered));
                }
            }
            (Kind::Single, Value::String(s)) if s.is_empty() => {}
            (Kind::Single, Value::String(s)) => {
                if !f.options.contains(&s.as_str()) {
                    return Err(format!("{} の選択肢にありません: {s}", f.label));
                }
                out.insert(f.key.into(), json!(s));
            }
            (Kind::Text, Value::String(s)) => {
                let t: String = s.trim().chars().take(TEXT_MAX).collect();
                if !t.is_empty() {
                    out.insert(f.key.into(), json!(t));
                }
            }
            _ => return Err(format!("{} の形が正しくありません", f.label)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_keeps_option_order_and_drops_duplicates() {
        let g = get("nature").unwrap();
        let d = json!({"sounds": ["虫", "鳥", "虫"], "unknown": "x"});
        let out = validate_details(g, Some(&d)).unwrap();
        assert_eq!(out.get("sounds").unwrap(), &json!(["鳥", "虫"]));
        assert!(out.get("unknown").is_none());
    }

    #[test]
    fn rejects_values_outside_options() {
        let g = get("radio").unwrap();
        assert!(validate_details(g, Some(&json!({"band": "UHF"}))).is_err());
        assert!(validate_details(g, Some(&json!({"band": ["FM"]}))).is_err());
        let ok = validate_details(g, Some(&json!({"band": "短波", "station": "  R. Thailand "}))).unwrap();
        assert_eq!(ok.get("station").unwrap(), "R. Thailand");
    }

    #[test]
    fn definitions_have_every_genre_in_order() {
        let d = definitions();
        assert_eq!(d["order"], json!(["nature", "music", "radio"]));
        assert_eq!(d["genres"]["music"]["label"], "音楽・祭り");
        assert!(d["genres"]["nature"].get("preset").is_none());
        let freq = &d["genres"]["radio"]["fields"][1];
        assert_eq!((&freq["key"], &freq["type"]), (&json!("frequency"), &json!("text")));
        assert!(freq["hint"].as_str().unwrap().contains("kHz"));
    }

    #[test]
    fn field_keys_are_unique_and_choices_have_options() {
        for g in GENRES {
            for (i, f) in g.fields.iter().enumerate() {
                assert!(g.fields[..i].iter().all(|o| o.key != f.key), "{}.{}", g.key, f.key);
                assert_eq!(f.kind == Kind::Text, f.options.is_empty(), "{}.{}", g.key, f.key);
            }
        }
    }
}
