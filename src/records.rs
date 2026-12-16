//! 録音のメタデータの検査と、原本フォルダの決まりごと。

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::db::{Photo, Recording};
use crate::plan;
use crate::profiles::{self, Profile};
use crate::sources;

pub const TITLE_MAX: usize = 120;
pub const PLACE_MAX: usize = 120;
pub const NOTE_MAX: usize = 4000;
pub const TAG_MAX: usize = 40;
pub const TAGS_MAX: usize = 20;
pub const PHOTOS_MAX: usize = 10;

/// 画面から来るメタデータ。作成ではすべて、編集では渡した項目だけを見る。
#[derive(Debug, Default, Deserialize)]
pub struct MetaInput {
    pub title: Option<String>,
    /// 音の分類のキーの並び（先頭が主な音）
    pub sources: Option<Vec<String>>,
    pub details: Option<Value>,
    pub tags: Option<Value>,
    pub note: Option<String>,
    pub place: Option<String>,
    pub recorded_on: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// 英語のページに出す文（validate_en）。編集では渡すと全部を置き換える
    pub en: Option<Value>,
}

/// 検査済みのメタデータ。
#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub title: String,
    pub sources: Vec<String>,
    pub details: Map<String, Value>,
    pub tags: Vec<String>,
    pub note: String,
    pub place: String,
    pub recorded_on: String,
    /// 位置（後から足してもよい）
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub en: Map<String, Value>,
}

fn text(value: Option<&str>, limit: usize, label: &str, required: bool) -> Result<String, String> {
    let t = value.unwrap_or("").trim().to_string();
    if required && t.is_empty() {
        return Err(format!("{label}を入れてください"));
    }
    if t.chars().count() > limit {
        return Err(format!("{label}は {limit} 文字までです"));
    }
    Ok(t)
}

/// タグの重なりを見る形：大文字小文字と、カタカナ・ひらがなを区別しない。
/// 全角半角（NFKC）は画面が送る前にそろえる（サーバーは Unicode の表を持たない）
fn tag_key(t: &str) -> String {
    t.to_lowercase()
        .chars()
        .map(|c| match c {
            'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// タグを並べ直す。区切りはカンマ（`,` `、` `，`）だけで、スペースはタグの中に残す（「dawn chorus」）。
/// 頭の # を外し、続くスペースは 1 つにする。重なり（tag_key が同じ）は先のものを残す
pub fn normalize_tags(value: Option<&Value>) -> Result<Vec<String>, String> {
    let raw: Vec<String> = match value {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => s.split([',', '、', '，']).map(String::from).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(String::from).ok_or("タグは文字で渡してください".to_string()))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("タグはリストか、カンマ区切りの文字で渡してください".into()),
    };
    let mut out: Vec<String> = Vec::new();
    for t in raw {
        let t = t.trim().trim_start_matches(['#', '＃']).split_whitespace().collect::<Vec<_>>().join(" ");
        if t.is_empty() {
            continue;
        }
        if t.chars().count() > TAG_MAX {
            return Err(format!("タグは 1 つ {TAG_MAX} 文字までです"));
        }
        if !out.iter().any(|o| tag_key(o) == tag_key(&t)) {
            out.push(t);
        }
    }
    if out.len() > TAGS_MAX {
        return Err(format!("タグは {TAGS_MAX} 個までです"));
    }
    Ok(out)
}

/// 英語の長さの上限は、日本語の上限のこの倍（英訳は日本語より文字が 2〜3 倍多くなる）。
/// 管理画面の英語の欄の maxlength も同じ値にする
pub const EN_FACTOR: usize = 3;

/// 英語を入れられる項目：タイトル・場所の名前・メモと、分類の並び（検査済み）に出す言葉の項目。
/// （キー, 長さの上限, 名前）
fn english_items(sources: &[String]) -> Vec<(&'static str, usize, &'static str)> {
    let mut out = vec![
        ("title", TITLE_MAX * EN_FACTOR, "タイトル"),
        ("place", PLACE_MAX * EN_FACTOR, "場所の名前"),
        ("note", NOTE_MAX * EN_FACTOR, "メモ"),
    ];
    out.extend(sources::translated_for(sources).map(|f| (f.key, sources::TEXT_MAX * EN_FACTOR, f.label)));
    out
}

/// 英語の文の検査。英語を入れられる項目だけを残し（ほかのキーは捨てる）、前後の空白を除いて空は外す。
/// 英語の無い項目は、英語のページでも日本語のまま出す。
pub fn validate_en(sources: &[String], value: Option<&Value>) -> Result<Map<String, Value>, String> {
    let empty = Map::new();
    let input = match value {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => return Err("英語はオブジェクトで渡してください".into()),
    };
    let mut out = Map::new();
    for (key, limit, label) in english_items(sources) {
        match input.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                let t = text(Some(s.as_str()), limit, &format!("英語の{label}"), false)?;
                if !t.is_empty() {
                    out.insert(key.into(), json!(t));
                }
            }
            Some(_) => return Err(format!("英語の{label}は文字で渡してください")),
        }
    }
    Ok(out)
}

/// 分類を変えたときに、もう出さない項目の英語を外す（タイトル・場所の名前・メモは残る）。
pub fn prune_en(sources: &[String], en: &Map<String, Value>) -> Map<String, Value> {
    let keep: Vec<&str> = english_items(sources).into_iter().map(|(k, _, _)| k).collect();
    en.iter().filter(|(k, _)| keep.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// YYYY-MM-DD で、実在する日付か。
pub fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| s[r].bytes().all(|c| c.is_ascii_digit());
    if !(digits(0..4) && digits(5..7) && digits(8..10)) {
        return false;
    }
    let (y, m, d): (u32, u32, u32) =
        (s[0..4].parse().unwrap(), s[5..7].parse().unwrap(), s[8..10].parse().unwrap());
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1900..=2200).contains(&y) && (1..=days).contains(&d)
}

fn coords(lat: Option<f64>, lon: Option<f64>) -> Result<Option<(f64, f64)>, String> {
    match (lat, lon) {
        (None, None) => Ok(None),
        (Some(la), Some(lo)) => {
            if !(-90.0..=90.0).contains(&la) || !(-180.0..=180.0).contains(&lo) {
                return Err("緯度・経度が範囲外です".into());
            }
            let r = |x: f64| (x * 1e6).round() / 1e6;
            Ok(Some((r(la), r(lo))))
        }
        _ => Err("緯度と経度は両方渡してください".into()),
    }
}

/// 作成のときの検査。録音日は必須。位置は後から足してもよい（音声と位置がそろうまで処理しない）。
pub fn validate_new(input: &MetaInput) -> Result<Meta, String> {
    let sources = sources::validate_sources(input.sources.as_deref().unwrap_or_default())?;
    let recorded_on = input.recorded_on.clone().unwrap_or_default();
    if !valid_date(&recorded_on) {
        return Err("録音日は YYYY-MM-DD で渡してください".into());
    }
    let location = coords(input.lat, input.lon)?;
    Ok(Meta {
        title: text(input.title.as_deref(), TITLE_MAX, "タイトル", true)?,
        details: sources::validate_details(&sources, input.details.as_ref())?,
        en: validate_en(&sources, input.en.as_ref())?,
        sources,
        tags: normalize_tags(input.tags.as_ref())?,
        note: text(input.note.as_deref(), NOTE_MAX, "メモ", false)?,
        place: text(input.place.as_deref(), PLACE_MAX, "場所の名前", false)?,
        recorded_on,
        lat: location.map(|l| l.0),
        lon: location.map(|l| l.1),
    })
}

/// 使う型（型を選んでいなければ、分類と種類から決めたおすすめの型）。
pub fn profile_in_use(rec: &Recording) -> &'static Profile {
    plan::choose(profiles::recommend(&rec.sources, &rec.details), &rec.plan)
}

fn profile_of(rec: &Recording) -> &'static str {
    profile_in_use(rec).key
}

/// 編集。渡された項目だけを rec に当てる。分類や種類を直して使う型が変わり、マスタリングを
/// やり直すなら true（型を自分で選んでいれば、分類を直しても変わらない）。
pub fn apply_patch(rec: &mut Recording, input: &MetaInput) -> Result<bool, String> {
    let before = profile_of(rec);
    if let Some(s) = &input.sources {
        rec.sources = sources::validate_sources(s)?;
        // もう出さない項目の値と英語は外す（渡されれば、下で置き換わる）
        rec.details = sources::prune_details(&rec.sources, &rec.details);
        rec.en = prune_en(&rec.sources, &rec.en);
    }
    if input.details.is_some() {
        rec.details = sources::validate_details(&rec.sources, input.details.as_ref())?;
    }
    if input.en.is_some() {
        rec.en = validate_en(&rec.sources, input.en.as_ref())?;
    }
    if input.title.is_some() {
        rec.title = text(input.title.as_deref(), TITLE_MAX, "タイトル", true)?;
    }
    if input.tags.is_some() {
        rec.tags = normalize_tags(input.tags.as_ref())?;
    }
    if input.note.is_some() {
        rec.note = text(input.note.as_deref(), NOTE_MAX, "メモ", false)?;
    }
    if input.place.is_some() {
        rec.place = text(input.place.as_deref(), PLACE_MAX, "場所の名前", false)?;
    }
    if let Some(d) = &input.recorded_on {
        if !valid_date(d) {
            return Err("録音日は YYYY-MM-DD で渡してください".into());
        }
        rec.recorded_on = d.clone();
    }
    // 位置は足すか直すだけ（消せない）
    if let Some((lat, lon)) = coords(input.lat, input.lon)? {
        rec.lat = Some(lat);
        rec.lon = Some(lon);
    }
    Ok(profile_of(rec) != before)
}

/// 読みやすい ID：録音日 + 乱数（例 20261215-3fa9c1）。
pub fn new_id(recorded_on: &str) -> String {
    let mut b = [0u8; 3];
    getrandom::fill(&mut b).expect("乱数が取れません");
    format!("{}-{:02x}{:02x}{:02x}", recorded_on.replace('-', ""), b[0], b[1], b[2])
}

pub fn is_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 15
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// 画面が作るアップロード ID（UUID の小文字）か。
pub fn is_upload_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}

/// 元のファイル名の拡張子（小文字・英数字 1〜5 文字）。無ければ空。
pub fn safe_ext(name: &str) -> String {
    match Path::new(name).extension().and_then(|e| e.to_str()) {
        Some(e) if (1..=5).contains(&e.len()) && e.bytes().all(|c| c.is_ascii_alphanumeric()) => {
            format!(".{}", e.to_ascii_lowercase())
        }
        _ => String::new(),
    }
}

/// 原本のフォルダに、メタデータの写しを置く（DB が無くても原本だけで中身がわかるように）。
pub fn write_meta_json(folder: &Path, rec: &Recording, pics: &[Photo]) -> std::io::Result<()> {
    let data = json!({
        "id": rec.id, "title": rec.title, "sources": rec.sources, "details": rec.details,
        "tags": rec.tags, "note": rec.note, "lat": rec.lat, "lon": rec.lon, "place": rec.place,
        "en": rec.en,
        "recorded_on": rec.recorded_on, "audio_file": rec.audio_file, "audio_name": rec.audio_name,
        "created_at": rec.created_at,
        // 公開をやめた（MP3 と写真は公開ディレクトリの外に置いている）
        "hidden": rec.hidden,
        // 仕上げ版（master-<n>.<拡張子>）と、マスタリングの上書き（use_master なら最後の仕上げ版を公開）
        "masters": rec.masters, "plan": rec.plan,
        "photos": pics.iter().map(|p| json!({"file": p.file, "name": p.name})).collect::<Vec<_>>(),
    });
    let tmp = folder.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&data).unwrap_or_default())?;
    std::fs::rename(tmp, folder.join("meta.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> MetaInput {
        MetaInput {
            title: Some(" 夜明けの森 ".into()),
            sources: Some(vec!["biophony".into(), "geophony".into()]),
            details: Some(json!({"scene": ["森"], "species": "オオルリ"})),
            tags: Some(json!("#dawn, 鳥、Dawn，dawn　 chorus, トリ, とり")),
            recorded_on: Some("2026-12-15".into()),
            lat: Some(18.7883),
            lon: Some(98.9853),
            ..Default::default()
        }
    }

    #[test]
    fn validates_a_new_recording() {
        let m = validate_new(&input()).unwrap();
        assert_eq!(m.title, "夜明けの森");
        // カンマで区切り、スペースは中に残す。大文字小文字、カタカナとひらがなの違いは同じタグとして先を残す
        assert_eq!(m.tags, vec!["dawn", "鳥", "dawn chorus", "トリ"]);
        assert_eq!(m.sources, vec!["biophony", "geophony"]);
        assert_eq!(Value::Object(m.details), json!({"scene": ["森"], "species": "オオルリ"}));
        assert!(validate_new(&MetaInput { sources: None, ..input() }).is_err());
        assert!(validate_new(&MetaInput { sources: Some(vec!["nature".into()]), ..input() }).is_err());
    }

    fn saved() -> Recording {
        let m = validate_new(&input()).unwrap();
        let (_dir, _conn, mut rec) = crate::db::tests::setup();
        (rec.title, rec.sources, rec.details, rec.en) = (m.title, m.sources, m.details, m.en);
        rec
    }

    fn patch(v: Value) -> MetaInput {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn remastering_follows_the_profile_in_use() {
        let mut rec = saved();
        // 分類を変えても、おすすめの型が同じ（残す）ならやり直さない。もう出さない項目は外れる
        assert!(!apply_patch(&mut rec, &patch(json!({"sources": ["geophony", "anthrophony"]}))).unwrap());
        assert_eq!(Value::Object(rec.details.clone()), json!({"scene": ["森"]}));
        // 主な音が人で、種類に祭りがあれば、そろえるになるのでやり直す
        let p = patch(json!({"sources": ["anthrophony"], "details": {"scene": ["森"], "kind": ["祭り"]}}));
        assert!(apply_patch(&mut rec, &p).unwrap());
        // 種類だけ直しても、型が変われば同じ
        assert!(apply_patch(&mut rec, &patch(json!({"details": {"kind": ["話し声"]}}))).unwrap());
        assert!(!apply_patch(&mut rec, &patch(json!({"title": "x"}))).unwrap());
        // 型を自分で選んでいれば、分類を直しても型は変わらず、やり直さない
        rec.plan.profile = Some("even".into());
        assert!(!apply_patch(&mut rec, &patch(json!({"sources": ["radio"]}))).unwrap());
        assert!(apply_patch(&mut rec, &patch(json!({"sources": []}))).is_err());
        assert!(apply_patch(&mut rec, &patch(json!({"details": {"band": "UHF"}}))).is_err());
    }

    #[test]
    fn english_is_kept_only_for_items_that_take_it() {
        let en = json!({
            "title": " Dawn in the forest ", "place": "", "note": null, "species": "Narcissus flycatcher",
            "frequency": "9410 kHz", "kind": "Festival", "unknown": "x",
        });
        let m = validate_new(&MetaInput { en: Some(en), ..input() }).unwrap();
        // 前後の空白を除き、空と、英語を入れない項目（周波数・選択肢）と知らないキーは捨てる
        assert_eq!(
            Value::Object(m.en),
            json!({"title": "Dawn in the forest", "species": "Narcissus flycatcher"})
        );
        // 長さの上限は日本語の 3 倍（英訳は文字が多くなる）
        assert!(validate_new(&MetaInput { en: Some(json!({"title": "x".repeat(360)})), ..input() }).is_ok());
        assert!(validate_new(&MetaInput { en: Some(json!({"title": "x".repeat(361)})), ..input() }).is_err());
        assert!(validate_new(&MetaInput { en: Some(json!({"species": 1})), ..input() }).is_err());
        assert!(validate_new(&MetaInput { en: Some(json!(["Dawn"])), ..input() }).is_err());
        let err =
            validate_new(&MetaInput { en: Some(json!({"note": "x".repeat(12001)})), ..input() }).unwrap_err();
        assert!(err.contains("英語のメモ"), "{err}");
    }

    #[test]
    fn english_follows_the_sources_and_is_replaced_by_an_edit() {
        let mut rec = saved();
        rec.en =
            validate_en(&rec.sources, Some(&json!({"title": "Dawn", "species": "Narcissus flycatcher"})))
                .unwrap();
        // 英語を渡さない編集では変わらない
        apply_patch(&mut rec, &patch(json!({"title": "朝"}))).unwrap();
        assert_eq!(
            Value::Object(rec.en.clone()),
            json!({"title": "Dawn", "species": "Narcissus flycatcher"})
        );
        // 生きものを外すと、生き物の名前の英語も外れる（タイトルは残る）
        apply_patch(&mut rec, &patch(json!({"sources": ["radio"]}))).unwrap();
        assert_eq!(Value::Object(rec.en.clone()), json!({"title": "Dawn"}));
        // 渡すと全部を置き換える。分類と一緒に渡せば、新しい分類の項目で見る
        let p = patch(json!({"sources": ["radio"], "en": {"station": "Radio Thailand", "species": "x"}}));
        apply_patch(&mut rec, &p).unwrap();
        assert_eq!(Value::Object(rec.en.clone()), json!({"station": "Radio Thailand"}));
        apply_patch(&mut rec, &patch(json!({"en": {}}))).unwrap();
        assert!(rec.en.is_empty());
    }

    #[test]
    fn a_location_can_be_added_but_not_removed() {
        let mut rec = saved();
        (rec.lat, rec.lon) = (None, None);
        apply_patch(&mut rec, &patch(json!({"title": "x"}))).unwrap();
        assert_eq!((rec.lat, rec.lon), (None, None));
        apply_patch(&mut rec, &patch(json!({"lat": 18.8, "lon": 98.9}))).unwrap();
        assert_eq!((rec.lat, rec.lon), (Some(18.8), Some(98.9)));
        apply_patch(&mut rec, &patch(json!({"lat": null, "lon": null}))).unwrap();
        assert_eq!((rec.lat, rec.lon), (Some(18.8), Some(98.9)));
    }

    #[test]
    fn the_date_is_required_and_the_location_can_come_later() {
        let m = validate_new(&MetaInput { lat: None, lon: None, ..input() }).unwrap();
        assert_eq!((m.lat, m.lon), (None, None));
        assert_eq!(validate_new(&input()).unwrap().lat, Some(18.7883));
        assert!(validate_new(&MetaInput { lon: None, ..input() }).is_err());
        assert!(validate_new(&MetaInput { lat: Some(91.0), ..input() }).is_err());
        assert!(validate_new(&MetaInput { recorded_on: Some("2026-02-30".into()), ..input() }).is_err());
        assert!(validate_new(&MetaInput { title: Some("  ".into()), ..input() }).is_err());
    }

    #[test]
    fn dates() {
        assert!(valid_date("2028-02-29"));
        assert!(!valid_date("2026-02-29"));
        assert!(!valid_date("2026-13-01"));
        assert!(!valid_date("2026-1-01"));
    }

    #[test]
    fn ids() {
        let id = new_id("2026-12-15");
        assert!(id.starts_with("20261215-"), "{id}");
        assert!(is_id(&id));
        assert!(!is_id("../../etc/passwd"));
        assert!(is_upload_id("0f8fad5b-d9cb-469f-a165-70867728950e"));
        assert!(!is_upload_id("0f8fad5b-d9cb-469f-a165-70867728950e/.."));
        assert_eq!(safe_ext("ZOOM0001.WAV"), ".wav");
        assert_eq!(safe_ext("a.tar.gz"), ".gz");
        assert_eq!(safe_ext("noext"), "");
        assert_eq!(safe_ext("x.wav;rm"), "");
    }
}
