//! 音の分類と、録音に付ける項目。
//!
//! 分類は Bernie Krause のサウンドスケープ・エコロジーの 3 つ（生きもの＝biophony、自然現象＝geophony、
//! 人＝anthrophony）に、ラジオ（受信した音。地図の場所は鳴っていた場所ではなく受信した場所）を足した 4 つ。
//! geophony には決まった日本語が無い（文献はカタカナで、生きもの以外の自然の音と説明する）ので「自然現象」と呼ぶ。
//! 1 つの録音に、主な音を 1 つと、ほかに聞こえる音をいくつでも付ける（並びの先頭が主な音）。
//! 点の色は主な音で決まり、絞り込みはどれかに当たれば出す。
//!
//! 項目と選択肢はここだけで決める。管理画面と公開ページは、ここから作った JSON（definitions）を読む。
//! 選択肢は（保存する値, 英語の名前）の組。保存する値は日本語のまま。
//! 言葉で書く文字の項目（生き物の名前など）には、録音ごとに英語も入れられる（translate）。
//! 周波数や時刻のように、どちらの言葉でも同じ書き方の項目には入れない。
//! マスタリングの型は profiles.rs にあり、分類とは結び付けない（分類からはおすすめを出すだけ）。

use serde_json::{Map, Value, json};

use crate::profiles;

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
    pub label_en: &'static str,
    pub kind: Kind,
    /// （保存する値, 英語の名前）
    pub options: &'static [(&'static str, &'static str)],
    /// 入力欄の例（文字の項目だけ）
    pub hint: &'static str,
    /// 英語も入れる文字の項目か（records::validate_en が読む）
    pub translate: bool,
}

impl Field {
    fn has(&self, value: &str) -> bool {
        self.options.iter().any(|(v, _)| *v == value)
    }
}

type Options = &'static [(&'static str, &'static str)];

const fn multi(key: &'static str, label: &'static str, label_en: &'static str, options: Options) -> Field {
    Field { key, label, label_en, kind: Kind::Multi, options, hint: "", translate: false }
}

const fn single(key: &'static str, label: &'static str, label_en: &'static str, options: Options) -> Field {
    Field { key, label, label_en, kind: Kind::Single, options, hint: "", translate: false }
}

/// 言葉で書く文字の項目（英語も入れる）
const fn text(key: &'static str, label: &'static str, label_en: &'static str, hint: &'static str) -> Field {
    Field { key, label, label_en, kind: Kind::Text, options: &[], hint, translate: true }
}

/// 数や記号で書く文字の項目（どちらの言葉でも同じなので、英語は入れない）
const fn literal(
    key: &'static str,
    label: &'static str,
    label_en: &'static str,
    hint: &'static str,
) -> Field {
    Field { key, label, label_en, kind: Kind::Text, options: &[], hint, translate: false }
}

#[derive(Debug)]
pub struct Source {
    pub key: &'static str,
    pub label: &'static str,
    pub label_en: &'static str,
    pub color: &'static str,
    /// この分類を付けたときだけ出す項目
    pub fields: &'static [Field],
}

pub const BIOPHONY: &str = "biophony";
pub const GEOPHONY: &str = "geophony";
pub const ANTHROPHONY: &str = "anthrophony";
pub const RADIO: &str = "radio";
/// 人の「種類」の項目（おすすめの型が読む）
pub const KIND: &str = "kind";

/// どの分類でも出す項目。
pub static SHARED: &[Field] = &[
    multi(
        "scene",
        "環境",
        "Setting",
        &[
            ("森", "Forest"),
            ("里山", "Satoyama"),
            ("草原", "Grassland"),
            ("山", "Mountain"),
            ("川・滝", "River / waterfall"),
            ("湖・池・湿地", "Lake / pond / wetland"),
            ("海・浜", "Sea / shore"),
            ("田畑", "Fields"),
            ("洞窟", "Cave"),
            ("街・村", "Town / village"),
            ("市場", "Market"),
            ("寺社", "Temple / shrine"),
            ("屋内", "Indoors"),
            ("乗り物", "On board"),
        ],
    ),
    single(
        "time",
        "時間帯",
        "Time of day",
        &[
            ("夜明け", "Dawn"),
            ("朝", "Morning"),
            ("昼", "Daytime"),
            ("夕方", "Evening"),
            ("夜", "Night"),
            ("深夜", "Late night"),
        ],
    ),
    multi(
        "weather",
        "天気",
        "Weather",
        &[
            ("晴れ", "Clear"),
            ("曇り", "Cloudy"),
            ("雨", "Rain"),
            ("雪", "Snow"),
            ("霧", "Fog"),
            ("強い風", "Strong wind"),
        ],
    ),
];

/// 並び順もこの順。
pub static SOURCES: &[Source] = &[
    Source {
        key: BIOPHONY,
        label: "生きもの",
        label_en: "Wildlife",
        color: "#2f8f5b",
        fields: &[text("species", "生き物の名前", "Species", "例：ヒグラシ、オオルリ")],
    },
    Source { key: GEOPHONY, label: "自然現象", label_en: "Elements", color: "#2b7bb9", fields: &[] },
    Source {
        key: ANTHROPHONY,
        label: "人",
        label_en: "People",
        color: "#d0612a",
        fields: &[
            multi(
                KIND,
                "種類",
                "Kind",
                &[
                    ("演奏", "Music"),
                    ("歌", "Song"),
                    ("踊り", "Dance"),
                    ("祭り", "Festival"),
                    ("読経・祈り", "Chant / prayer"),
                    ("儀式", "Ritual"),
                    ("話し声", "Voices"),
                    ("物売り・呼び声", "Vendors / calls"),
                    ("鐘", "Bells"),
                    ("乗り物", "Vehicles"),
                    ("機械・工事", "Machines / construction"),
                    ("暮らしの音", "Daily life"),
                ],
            ),
            text("event", "行事・曲名", "Event / piece", "例：祇園祭 宵山、ケチャ"),
            text("performer", "演者・団体", "Performers", "例：鉾町の囃子方"),
            text("instruments", "楽器", "Instruments", "例：鉦、太鼓、笛"),
        ],
    },
    Source {
        key: RADIO,
        label: "ラジオ",
        label_en: "Radio",
        color: "#8a4fbf",
        fields: &[
            single(
                "band",
                "バンド",
                "Band",
                &[
                    ("中波（AM）", "Medium wave (AM)"),
                    ("FM", "FM"),
                    ("短波", "Shortwave"),
                    ("長波", "Longwave"),
                    ("エアバンド", "Airband"),
                    ("アマチュア無線", "Amateur radio"),
                    ("その他", "Other"),
                ],
            ),
            literal("frequency", "周波数", "Frequency", "例：9410 kHz、82.5 MHz"),
            text("station", "局名", "Station", "例：BBC World Service"),
            // 番組表と突き合わせないので、現地の時刻で書く。キーが time_utc なのは初めは UTC だった名残で、
            // 保存した録音の details に残っているキーを変えないため
            literal("time_utc", "受信した時刻（現地）", "Time received (local)", "例：21:30"),
            text("language", "言語", "Language", "例：タイ語"),
            multi(
                "content",
                "内容",
                "Content",
                &[
                    ("ニュース", "News"),
                    ("音楽", "Music"),
                    ("トーク", "Talk"),
                    ("宗教", "Religious"),
                    ("時報・ビーコン", "Time signal / beacon"),
                    ("数字・暗号", "Numbers / coded"),
                    ("不明", "Unknown"),
                ],
            ),
            single(
                "reception",
                "受信状態",
                "Reception",
                &[("良い", "Good"), ("普通", "Fair"), ("弱い・混信", "Weak / interference")],
            ),
            text("receiver", "受信機・アンテナ", "Receiver / antenna", "例：Tecsun PL-330、ロッドアンテナ"),
        ],
    },
];

pub const TEXT_MAX: usize = 200;

pub fn get(key: &str) -> Option<&'static Source> {
    SOURCES.iter().find(|s| s.key == key)
}

/// 分類の並び（検査済み）に出す項目：共通の項目、続いて分類の並びの順に、それぞれの項目。
pub fn fields_for(sources: &[String]) -> impl Iterator<Item = &'static Field> + '_ {
    SHARED.iter().chain(sources.iter().filter_map(|k| get(k)).flat_map(|s| s.fields.iter()))
}

/// 分類の並びの検査。知らない分類はエラー、重なりは後ろを消す。先頭が主な音なので、空は断る。
pub fn validate_sources(input: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for k in input {
        let s = get(k).ok_or_else(|| format!("音の分類にありません: {k}"))?;
        if !out.iter().any(|o| o == s.key) {
            out.push(s.key.into());
        }
    }
    if out.is_empty() {
        return Err("主な音を選んでください".into());
    }
    Ok(out)
}

fn field_json(f: &Field) -> Value {
    json!({
        "key": f.key,
        "label": f.label,
        "label_en": f.label_en,
        "type": match f.kind { Kind::Multi => "multi", Kind::Single => "single", Kind::Text => "text" },
        "options": f.options.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        "options_en": f.options.iter().map(|(_, en)| *en).collect::<Vec<_>>(),
        "hint": f.hint,
        "translate": f.translate,
    })
}

/// 画面に渡す定義：分類と項目、マスタリングの型の名前と既定の値（フィルタの中身は除く）。
pub fn definitions() -> Value {
    let mut sources = Map::new();
    for s in SOURCES {
        sources.insert(
            s.key.into(),
            json!({
                "label": s.label, "label_en": s.label_en, "color": s.color,
                "fields": s.fields.iter().map(field_json).collect::<Vec<_>>(),
            }),
        );
    }
    json!({
        "order": SOURCES.iter().map(|s| s.key).collect::<Vec<_>>(),
        "sources": sources,
        "shared": SHARED.iter().map(field_json).collect::<Vec<_>>(),
        "profiles": profiles::PROFILES.iter().map(|p| json!({
            "key": p.key, "label": p.label,
            "target_lufs": p.preset.target_lufs, "max_limit_db": p.preset.max_limit_db,
        })).collect::<Vec<_>>(),
    })
}

/// 分類の並び（検査済み）に出す項目のうち、英語も入れる項目。
pub fn translated_for(sources: &[String]) -> impl Iterator<Item = &'static Field> + '_ {
    fields_for(sources).filter(|f| f.translate)
}

/// 分類の並び（検査済み）の項目に沿った値だけを残す。選択肢にない値はエラーにする。
/// 選んでいない分類の項目は、渡されても捨てる。
pub fn validate_details(sources: &[String], details: Option<&Value>) -> Result<Map<String, Value>, String> {
    let empty = Map::new();
    let input = match details {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => return Err("details はオブジェクトで渡してください".into()),
    };
    let mut out = Map::new();
    for f in fields_for(sources) {
        let Some(value) = input.get(f.key) else { continue };
        match (f.kind, value) {
            (_, Value::Null) => {}
            (Kind::Multi, Value::Array(items)) => {
                let mut picked = Vec::new();
                for item in items {
                    let Some(s) = item.as_str() else {
                        return Err(format!("{} は文字のリストで渡してください", f.label));
                    };
                    if !f.has(s) {
                        return Err(format!("{} の選択肢にありません: {s}", f.label));
                    }
                    picked.push(s);
                }
                // 選択肢の順にそろえ、重複を消す
                let ordered: Vec<&str> =
                    f.options.iter().map(|(v, _)| *v).filter(|o| picked.contains(o)).collect();
                if !ordered.is_empty() {
                    out.insert(f.key.into(), json!(ordered));
                }
            }
            (Kind::Single, Value::String(s)) if s.is_empty() => {}
            (Kind::Single, Value::String(s)) => {
                if !f.has(s) {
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

/// 分類を変えたときに、もう出さない項目の値を外す（値そのものは検査しない）。
pub fn prune_details(sources: &[String], details: &Map<String, Value>) -> Map<String, Value> {
    let keep: Vec<&str> = fields_for(sources).map(|f| f.key).collect();
    details.iter().filter(|(k, _)| keep.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn multi_keeps_option_order_and_drops_duplicates() {
        let d = json!({"scene": ["寺社", "森", "寺社"], "unknown": "x"});
        let out = validate_details(&keys(&[BIOPHONY]), Some(&d)).unwrap();
        assert_eq!(out.get("scene").unwrap(), &json!(["森", "寺社"]));
        assert!(out.get("unknown").is_none());
    }

    #[test]
    fn rejects_values_outside_options() {
        let radio = keys(&[RADIO]);
        assert!(validate_details(&radio, Some(&json!({"band": "UHF"}))).is_err());
        assert!(validate_details(&radio, Some(&json!({"band": ["FM"]}))).is_err());
        let ok =
            validate_details(&radio, Some(&json!({"band": "短波", "station": "  R. Thailand "}))).unwrap();
        assert_eq!(ok.get("station").unwrap(), "R. Thailand");
    }

    #[test]
    fn only_fields_of_the_chosen_sources_are_kept() {
        let d = json!({"time": "夜明け", "species": "オオルリ", "kind": ["祭り"], "band": "FM"});
        let out = validate_details(&keys(&[BIOPHONY, ANTHROPHONY]), Some(&d)).unwrap();
        assert_eq!(Value::Object(out), json!({"time": "夜明け", "species": "オオルリ", "kind": ["祭り"]}));
        let saved = validate_details(&keys(&[BIOPHONY, ANTHROPHONY]), Some(&d)).unwrap();
        assert_eq!(Value::Object(prune_details(&keys(&[GEOPHONY]), &saved)), json!({"time": "夜明け"}));
    }

    #[test]
    fn sources_are_checked() {
        assert_eq!(validate_sources(&keys(&[RADIO, BIOPHONY, RADIO])).unwrap(), keys(&[RADIO, BIOPHONY]));
        assert!(validate_sources(&[]).is_err());
        assert!(validate_sources(&keys(&["nature"])).is_err());
    }

    #[test]
    fn definitions_have_every_source_in_order() {
        let d = definitions();
        assert_eq!(d["order"], json!([BIOPHONY, GEOPHONY, ANTHROPHONY, RADIO]));
        assert_eq!(
            (&d["sources"][GEOPHONY]["label"], &d["sources"][GEOPHONY]["label_en"]),
            (&json!("自然現象"), &json!("Elements"))
        );
        let freq = &d["sources"][RADIO]["fields"][1];
        assert_eq!((&freq["key"], &freq["type"]), (&json!("frequency"), &json!("text")));
        assert!(freq["hint"].as_str().unwrap().contains("kHz"));
        let scene = &d["shared"][0];
        assert_eq!((&scene["options"][0], &scene["options_en"][0]), (&json!("森"), &json!("Forest")));
        // マスタリングの型は名前と既定の値だけで、フィルタの中身は出さない
        assert_eq!(d["profiles"][0]["key"], profiles::PROFILES[0].key);
        assert!(d["profiles"][0].get("highpass_hz").is_none());
    }

    #[test]
    fn field_keys_are_unique_and_choices_have_options() {
        let all: Vec<&Field> = SHARED.iter().chain(SOURCES.iter().flat_map(|s| s.fields.iter())).collect();
        for (i, f) in all.iter().enumerate() {
            assert!(all[..i].iter().all(|o| o.key != f.key), "{}", f.key);
            assert_eq!(f.kind == Kind::Text, f.options.is_empty(), "{}", f.key);
            assert!(
                !f.label_en.is_empty() && f.options.iter().all(|(v, en)| !v.is_empty() && !en.is_empty())
            );
            assert!(!f.translate || f.kind == Kind::Text, "{}", f.key);
        }
    }

    #[test]
    fn words_take_english_and_numbers_do_not() {
        let all = keys(&[BIOPHONY, GEOPHONY, ANTHROPHONY, RADIO]);
        let translated: Vec<&str> = translated_for(&all).map(|f| f.key).collect();
        assert_eq!(
            translated,
            ["species", "event", "performer", "instruments", "station", "language", "receiver"]
        );
        let d = definitions();
        let radio = d["sources"][RADIO]["fields"].as_array().unwrap();
        let flag = |key: &str| radio.iter().find(|f| f["key"] == key).unwrap()["translate"].clone();
        assert_eq!(
            (flag("frequency"), flag("station"), flag("band")),
            (json!(false), json!(true), json!(false))
        );
    }
}
