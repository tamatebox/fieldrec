//! ffmpeg でのマスタリング。plan.rs が決めた計画どおりに作り、作った MP3 を測って確かめる。
//!
//! 1. 頭と終わりを切り、低域カット・（軽いコンプ）をかけた後の音量（EBU R128 の I）と真のピークを測る
//! 2. ゲイン = 目標 − I。上げ幅には上限を付け、リミッターで削る量にも上限を付けられる
//! 3. 出力のレートの 4 倍で真のピークを見てリミット → 出力のレートに戻す → フェード → MP3
//!    （alimiter はサンプルのピークしか見ないので、オーバーサンプルしないと真のピークがはみ出す）
//! 4. 作った MP3 を測る。MP3 にするときにピークが少しはみ出すので、上限を超えていたら
//!    リミッターの後ろでその分だけ下げて、1 回だけ作り直す（前段のゲインを下げても、
//!    リミッターが削る量が減るだけで、出力のピークは変わらない）
//!
//! 仕上げ版（render_master）は MP3 にするだけで、音には手を入れない。MP3 で、レートと
//! チャンネル数がそのまま使えるものは、作り直さずに音声だけを写す。
//!
//! 原本も仕上げ版も変えない。作ったファイルは一時ファイルに書き、置き換えるのはワーカーが決める。

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::plan::Plan;

/// リミッターの天井（dBTP、出力のレートの 4 倍で見たピーク）
pub const LIMIT_DBTP: f64 = -1.5;
/// 公開する MP3 の真のピークの上限（dBTP）。リミッターとの差は、MP3 にするときのはみ出しの分
pub const PEAK_MAX_DBTP: f64 = -1.0;
/// 作り直すとき、はみ出した分に足して下げる量（dB）。MP3 のはみ出しは、下げた量にきれいには比例しない
const CORRECTION_MARGIN_DB: f64 = 0.2;
const OVERSAMPLE: u32 = 4;
/// 真のピークを測るときのレート
const PEAK_RATE: u32 = 192000;
/// これより短い録音にはフェードを付けない（秒）
const FADE_MIN_DURATION: f64 = 4.0;
const FADE_IN: f64 = 0.5;
const FADE_OUT: f64 = 1.0;
/// LAME の VBR の品質（2 で平均 190kbps 前後）
const MP3_VBR_QUALITY: &str = "2";
/// 仕上げ版の真のピークがこれを超えたら警告する（dBTP）。仕上げ版には手を入れないので、
/// 上限（PEAK_MAX_DBTP）ではなく、再生で音が割れうるところで知らせる
const MASTER_WARN_DBTP: f64 = 0.0;
/// 途中でやり直しが入ったときに返す（失敗ではない）
pub const CANCELLED: &str = "やり直しが入ったので途中でやめました";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub duration: f64,
    pub sample_rate: u32,
    pub channels: u32,
    /// 音声が MP3 か（拡張子ではなく、ffprobe の codec_name で見る）
    pub mp3: bool,
    /// 音声が小数の PCM か（32bit float の WAV など。codec_name が pcm_f32le などの pcm_f…）
    pub float: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Loudness {
    /// 積分ラウドネス（LUFS）。無音に近ければ None
    pub i: Option<f64>,
    /// 真のピーク（dBTP）
    pub tp: Option<f64>,
    pub lra: Option<f64>,
    /// デコードした長さ（秒）
    pub duration: Option<f64>,
}

impl Loudness {
    fn to_json(self) -> Value {
        json!({ "i": self.i, "tp": self.tp, "lra": self.lra, "duration": self.duration })
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file()))
}

/// 処理中もほかのサービスを邪魔しないように、優先度を下げて動かす。
pub fn low_priority(program: &str) -> Command {
    match which("nice") {
        Some(nice) => {
            let mut c = Command::new(nice);
            c.args(["-n", "10", program]);
            c
        }
        None => Command::new(program),
    }
}

fn run(mut cmd: Command, what: &str) -> Result<std::process::Output, String> {
    let out = cmd.output().map_err(|e| format!("{what}を起動できません: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.trim().chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("{what}に失敗しました: {tail}"));
    }
    Ok(out)
}

/// 最初の音声ストリームの長さ・サンプルレート・チャンネル数。音声でなければエラー。
pub fn probe(path: &Path) -> Result<Probe, String> {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "stream=codec_name,sample_rate,channels:format=duration", "-of", "json"])
        .arg(path);
    let out = run(cmd, "音声の読み取り").map_err(|_| "音声として読めません".to_string())?;
    let v: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe の出力が読めません: {e}"))?;
    let s = v["streams"].get(0).ok_or("音声のストリームがありません")?;
    let num = |x: &Value| x.as_str().and_then(|t| t.parse::<f64>().ok()).or_else(|| x.as_f64());
    let duration = num(&v["format"]["duration"]).unwrap_or(0.0);
    let sample_rate = num(&s["sample_rate"]).unwrap_or(0.0) as u32;
    let channels = num(&s["channels"]).unwrap_or(0.0) as u32;
    if duration <= 0.0 || sample_rate == 0 || channels == 0 {
        return Err("長さ・サンプルレート・チャンネル数が読めません".into());
    }
    let codec = s["codec_name"].as_str().unwrap_or("");
    let (mp3, float) = (codec == "mp3", codec.starts_with("pcm_f"));
    Ok(Probe { duration, sample_rate, channels, mp3, float })
}

fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// ゲインより前にかける処理（頭と終わりを切る、チャンネル数の整理、帯域、コンプ）。
/// duration は原本の長さ（秒）。
pub fn pre_filters(plan: &Plan, pr: &Probe, duration: f64) -> Vec<String> {
    let mut f = Vec::new();
    if plan.trim_start > 0.0 || plan.trim_end > 0.0 {
        // -ss ではなく atrim で切り、時刻を 0 からに付け直す（フェードの位置が切った後の時刻になるように）
        f.push(format!(
            "atrim=start={:.3}:end={:.3},asetpts=PTS-STARTPTS",
            plan.trim_start,
            duration - plan.trim_end
        ));
    }
    if pr.channels > 2 {
        f.push("aformat=channel_layouts=stereo".to_string());
    }
    if plan.highpass_hz > 0 {
        f.push(format!("highpass=f={}:poles=2", plan.highpass_hz));
    }
    if plan.lowpass_hz > 0 {
        f.push(format!("lowpass=f={}:poles=2", plan.lowpass_hz));
    }
    if let Some(c) = plan.comp {
        f.push(format!(
            "acompressor=threshold={:.5}:ratio={}:attack=20:release=250:knee=4",
            db_to_linear(c.threshold_db),
            c.ratio
        ));
    }
    f
}

fn last_number(stderr: &str, key: &str) -> Option<f64> {
    stderr.lines().rev().find_map(|line| {
        let rest = &line[line.find(key)? + key.len()..];
        rest.split_whitespace().next()?.parse::<f64>().ok().filter(|x| x.is_finite())
    })
}

/// ebur128 と astats が stderr に出す結果を読む。
pub fn parse_measure(stderr: &str) -> Result<Loudness, String> {
    // ebur128 の要約は "    I:         -20.0 LUFS" の形。ゲートを通る音が無いと -70.0 になる
    let integrated = stderr
        .lines()
        .rev()
        .find_map(|l| {
            l.trim_start().strip_prefix("I:").map(|r| r.split_whitespace().next().map(str::to_string))
        })
        .ok_or("音量の測定結果がありません")?;
    let i = integrated.and_then(|s| s.parse::<f64>().ok()).filter(|x| x.is_finite() && *x > -70.0);
    let lra = stderr.lines().rev().find_map(|l| {
        l.trim_start().strip_prefix("LRA:").and_then(|r| r.split_whitespace().next()?.parse().ok())
    });
    let tp = last_number(stderr, "Peak level dB:");
    let samples = last_number(stderr, "Number of samples:");
    Ok(Loudness { i, tp, lra, duration: samples.map(|n| (n / PEAK_RATE as f64 * 1000.0).round() / 1000.0) })
}

/// filters をかけた後の音量（I・LRA）と真のピーク、デコードした長さを測る。
/// 真のピークは 192kHz にしてからのサンプルのピーク（loudnorm で測るより 4 倍ほど速く、値は同じ）。
pub fn measure(path: &Path, filters: &[String]) -> Result<Loudness, String> {
    let mut chain = filters.to_vec();
    chain.push("ebur128=framelog=quiet".into());
    // 出力の形式を dbl に決めておく。決めないと aresample と astats の間が s16 になり、32bit float の原本の
    // 0 dBFS を超える所が 0 dBFS で切られて、真のピークを低く測る（実録音で +30 dBFS が 0.0 になった）
    chain.push(format!("aresample={PEAK_RATE}:resampler=soxr,aformat=sample_fmts=dbl"));
    chain.push("astats=measure_perchannel=none:measure_overall=Peak_level+Number_of_samples".into());
    let mut cmd = low_priority("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-i"]).arg(path).args([
        "-map",
        "0:a:0",
        "-af",
        &chain.join(","),
        "-f",
        "null",
        "-",
    ]);
    let out = run(cmd, "音量の測定")?;
    parse_measure(&String::from_utf8_lossy(&out.stderr))
}

/// ゲイン（dB）と、リミッターで削る量の見積もり（dB）。
/// 無音に近いものは上げない。上げ幅は max_gain_db まで、下げ幅は 30dB まで。
/// max_limit_db があれば、リミッターがそれより多く削らないところでゲインを止める。
pub fn compute_gain(m: &Loudness, plan: &Plan) -> (f64, f64) {
    let want = m.i.map_or(0.0, |i| plan.target_lufs - i);
    let mut gain = want.min(plan.max_gain_db);
    if let (Some(cap), Some(tp)) = (plan.max_limit_db, m.tp) {
        gain = gain.min(LIMIT_DBTP - tp + cap);
    }
    gain = gain.max(-30.0);
    let limit = m.tp.map_or(0.0, |tp| (tp + gain - LIMIT_DBTP).max(0.0));
    (round2(gain), round2(limit))
}

pub fn output_sample_rate(pr: &Probe) -> u32 {
    if pr.sample_rate == 44100 || pr.sample_rate == 48000 { pr.sample_rate } else { 48000 }
}

/// MP3 を作るときのフィルタの全体。correction はリミッターの後ろで下げる量（dB、0 なら無し）。
pub fn render_chain(plan: &Plan, pr: &Probe, duration: f64, gain: f64, correction: f64) -> String {
    let sr = output_sample_rate(pr);
    let mut chain = pre_filters(plan, pr, duration);
    chain.push(format!("volume={gain:.2}dB"));
    // 先に出力のレートの 4 倍にする（8kHz の受信の録音でも、出力のレートでの真のピークを見る）
    chain.push(format!("aresample={}:resampler=soxr", sr * OVERSAMPLE));
    // latency=1 で遅れを戻す（無いと 5ms 遅れ、終わりの 5ms が落ちる）
    chain.push(format!(
        "alimiter=limit={:.4}:level=0:attack=5:release=50:latency=1",
        db_to_linear(LIMIT_DBTP)
    ));
    chain.push(format!("aresample={sr}:resampler=soxr"));
    if correction != 0.0 {
        chain.push(format!("volume={correction:.2}dB"));
    }
    let length = duration - plan.trim_start - plan.trim_end;
    if length >= FADE_MIN_DURATION {
        chain.push(format!("afade=t=in:st=0:d={FADE_IN}"));
        chain.push(format!("afade=t=out:st={:.3}:d={FADE_OUT}", length - FADE_OUT));
    }
    chain.join(",")
}

fn encode(src: &Path, dst: &Path, chain: &str, sr: u32) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut cmd = low_priority("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-map", "0:a:0", "-vn", "-map_metadata", "-1", "-af", chain])
        .args(["-ar", &sr.to_string(), "-c:a", "libmp3lame", "-q:a", MP3_VBR_QUALITY, "-f", "mp3"])
        .arg(dst);
    run(cmd, "MP3 の作成").map(|_| ())
}

/// 原本 src から計画どおりに MP3 を dst に作り、測って確かめる。受領書（JSON）を返す。
/// duration は原本の長さ（秒、デコードした長さ）。cancelled が true を返したら途中でやめる。
pub fn render(
    src: &Path,
    dst: &Path,
    plan: &Plan,
    pr: &Probe,
    duration: f64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    let stop = || if cancelled() { Err(CANCELLED.to_string()) } else { Ok(()) };
    let measured = measure(src, &pre_filters(plan, pr, duration))?;
    stop()?;
    let (gain, limit_db) = compute_gain(&measured, plan);
    let sr = output_sample_rate(pr);
    encode(src, dst, &render_chain(plan, pr, duration, gain, 0.0), sr)?;
    stop()?;
    let mut out = measure(dst, &[])?;
    let mut correction = 0.0;
    let mut warnings = Vec::new();
    if let Some(tp) = out.tp
        && tp > PEAK_MAX_DBTP
    {
        stop()?;
        correction = -round2(tp - PEAK_MAX_DBTP + CORRECTION_MARGIN_DB);
        encode(src, dst, &render_chain(plan, pr, duration, gain, correction), sr)?;
        stop()?;
        out = measure(dst, &[])?;
        if let Some(tp) = out.tp
            && tp > PEAK_MAX_DBTP
        {
            warnings.push(format!(
                "MP3 の真のピークが {tp:.2} dBTP で、上限の {PEAK_MAX_DBTP} dBTP を超えています"
            ));
        }
    }
    Ok(json!({
        "source": "original",
        "plan": plan.to_json(),
        "measured": measured.to_json(),
        "gain_db": gain,
        "limit_db": limit_db,
        "correction_db": correction,
        "output": out.to_json(),
        "sample_rate": sr,
        "channels": pr.channels.min(2),
        "warnings": warnings,
    }))
}

/// 音に手を入れずに MP3 を dst に作る（gain_db が 0 でなければ、その分だけ下げる）。
/// サンプルレートは output_sample_rate に、3 チャンネル以上はステレオにする。
/// 元が MP3 で、そのまま出せる形なら写すだけ。写したら true を返す。
fn plain_mp3(src: &Path, dst: &Path, pr: &Probe, gain_db: f64) -> Result<bool, String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let sr = output_sample_rate(pr);
    let copy = pr.mp3 && pr.sample_rate == sr && pr.channels <= 2 && gain_db == 0.0;
    let mut cmd = low_priority("ffmpeg");
    // -map 0:a:0 で音声だけにする（無いと、MP3 に埋め込まれたジャケットの絵まで公開の MP3 に入る）
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]).arg(src).args([
        "-map",
        "0:a:0",
        "-vn",
        "-map_metadata",
        "-1",
        "-fflags",
        "+bitexact",
    ]);
    if copy {
        cmd.args(["-c:a", "copy"]);
    } else {
        let mut chain = Vec::new();
        if pr.channels > 2 {
            chain.push("aformat=channel_layouts=stereo".to_string());
        }
        if gain_db != 0.0 {
            chain.push(format!("volume={gain_db:.2}dB"));
        }
        chain.push(format!("aresample={sr}:resampler=soxr"));
        cmd.args([
            "-af",
            &chain.join(","),
            "-ar",
            &sr.to_string(),
            "-c:a",
            "libmp3lame",
            "-q:a",
            MP3_VBR_QUALITY,
        ]);
    }
    cmd.args(["-f", "mp3"]).arg(dst);
    run(cmd, "MP3 の作成")?;
    Ok(copy)
}

/// 仕上げ版 src から、音に手を入れずに MP3 を dst に作り、測る。受領書（JSON）を返す。
/// file は仕上げ版のファイル名（受領書に残す）。
pub fn render_master(
    src: &Path,
    dst: &Path,
    file: &str,
    pr: &Probe,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    let copy = plain_mp3(src, dst, pr, 0.0)?;
    let sr = output_sample_rate(pr);
    if cancelled() {
        return Err(CANCELLED.into());
    }
    let out = measure(dst, &[])?;
    let mut warnings = Vec::new();
    if let Some(tp) = out.tp
        && tp > MASTER_WARN_DBTP
    {
        warnings.push(format!(
            "仕上げ版の真のピークが {tp:.2} dBTP です。機器によっては再生で音が割れます（手を入れずに出しています）"
        ));
    }
    Ok(json!({
        "source": "master",
        "master": file,
        "copied": copy,
        "output": out.to_json(),
        "sample_rate": sr,
        "channels": pr.channels.min(2),
        "warnings": warnings,
    }))
}

/// 原本のサンプルのピーク（dBFS）。無音なら None。小数（dbl）にしてから測る。
pub fn sample_peak(path: &Path) -> Result<Option<f64>, String> {
    let mut cmd = low_priority("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-i"]).arg(path).args([
        "-map",
        "0:a:0",
        "-af",
        "aformat=sample_fmts=dbl,astats=measure_perchannel=none:measure_overall=Peak_level",
        "-f",
        "null",
        "-",
    ]);
    let out = run(cmd, "ピークの測定")?;
    Ok(last_number(&String::from_utf8_lossy(&out.stderr), "Peak level dB:"))
}

/// 32bit float の原本を、録ったままの音にするときに下げる量（dB）。0 dBFS を超える所が無ければ 0。
/// 超えていれば MP3 では割れるので、ピークが PEAK_MAX_DBTP になるまで全体を下げる。
pub fn raw_gain(sample_peak: Option<f64>) -> f64 {
    match sample_peak {
        Some(p) if p > 0.0 => round2(PEAK_MAX_DBTP - p),
        _ => 0.0,
    }
}

/// 原本 src から、公開ページの「Original」（録ったままの音）の MP3 を dst に作る。
/// 頭と終わりも切らず、音量も変えない（0 dBFS を超えて割れる 32bit float の原本だけは raw_gain の分だけ下げる）。
/// 下げた量（dB、下げなければ 0）を返す。
pub fn render_raw(src: &Path, dst: &Path, pr: &Probe, cancelled: &dyn Fn() -> bool) -> Result<f64, String> {
    // 0 dBFS より上の音まで録れるのは小数の PCM（32bit float）だけ。整数の原本は 0 dBFS を超えない。
    // AAC や MP3 の原本はデコードでわずかに超えることがあるが、1 ms に満たないはみ出しで、元のファイルを
    // 鳴らしても同じなので、下げずに元のまま出す（実録音の iPhone の AAC で +0.66 dB、いちばん長くて 0.33 ms）
    let gain = if pr.float { raw_gain(sample_peak(src)?) } else { 0.0 };
    if cancelled() {
        return Err(CANCELLED.into());
    }
    plain_mp3(src, dst, pr, gain)?;
    Ok(gain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{self, Overrides};
    use crate::profiles::{self, KEEP, RECEIVED};

    const STDERR: &str = "[Parsed_ebur128_0 @ 0x1] Summary:\n\n  Integrated loudness:\n    I:         -41.7 LUFS\n    Threshold: -51.7 LUFS\n\n  Loudness range:\n    LRA:         3.4 LU\n    Threshold: -64.9 LUFS\n    LRA low:   -48.6 LUFS\n    LRA high:  -48.5 LUFS\n[Parsed_astats_2 @ 0x2] Overall\n[Parsed_astats_2 @ 0x2] Peak level dB: -21.117868\n[Parsed_astats_2 @ 0x2] Number of samples: 11520000\n";

    fn keep(ov: Overrides) -> Plan {
        plan::decide(profiles::get(KEEP).unwrap(), 60.0, &ov).unwrap()
    }

    #[test]
    fn raw_is_lowered_only_where_it_would_clip() {
        assert_eq!(raw_gain(None), 0.0);
        assert_eq!(raw_gain(Some(-3.0)), 0.0);
        assert_eq!(raw_gain(Some(0.0)), 0.0);
        // 32bit float で +6 dBFS まであるものは、ピークが -1.0 になるまで下げる
        assert_eq!(raw_gain(Some(6.0)), -7.0);
    }

    #[test]
    fn parses_ebur128_and_astats() {
        let l = parse_measure(STDERR).unwrap();
        assert_eq!((l.i, l.lra, l.tp, l.duration), (Some(-41.7), Some(3.4), Some(-21.117868), Some(60.0)));
        assert!(parse_measure("no summary").is_err());
    }

    #[test]
    fn silence_is_not_measured_as_a_number() {
        let l =
            parse_measure("    I:         -70.0 LUFS\n    LRA:         0.0 LU\n[x] Peak level dB: -inf\n")
                .unwrap();
        assert_eq!((l.i, l.tp), (None, None));
        assert_eq!(compute_gain(&l, &keep(Overrides::default())), (0.0, 0.0));
    }

    #[test]
    fn gain_is_capped() {
        let p = keep(Overrides::default());
        let m = |i: f64, tp: f64| Loudness { i: Some(i), tp: Some(tp), ..Default::default() };
        // 目標 -23：-33 なら +10。ピーク -5 なら、リミッターは -5+10-(-1.5) = 6.5 dB 削る見込み
        assert_eq!(compute_gain(&m(-33.0, -5.0), &p), (10.0, 6.5));
        assert_eq!(compute_gain(&m(-60.0, -30.0), &p).0, 15.0);
        assert_eq!(compute_gain(&m(-5.0, 0.0), &p), (-18.0, 0.0));
        // 削ってよい量が 0 なら、リニアで届くところ（天井 - ピーク）まで
        let linear = keep(Overrides { max_limit_db: Some(0.0), ..Default::default() });
        assert_eq!(compute_gain(&m(-33.0, -5.0), &linear), (3.5, 0.0));
        let some = keep(Overrides { max_limit_db: Some(4.0), ..Default::default() });
        assert_eq!(compute_gain(&m(-33.0, -5.0), &some), (7.5, 4.0));
    }

    #[test]
    fn the_chain_trims_then_limits_oversampled() {
        let pr = Probe { duration: 60.0, sample_rate: 8000, channels: 4, mp3: false, float: false };
        let p = keep(Overrides { trim_start: Some(1.5), trim_end: Some(2.0), ..Default::default() });
        let c = render_chain(&p, &pr, 60.0, 6.0, -0.3);
        let at = |s: &str| c.find(s).unwrap_or_else(|| panic!("{s} が無い: {c}"));
        assert!(
            c.starts_with("atrim=start=1.500:end=58.000,asetpts=PTS-STARTPTS,aformat=channel_layouts=stereo")
        );
        // 8kHz でも、出力の 48kHz の 4 倍でリミットしてから 48kHz に戻し、その後ろで下げる
        assert!(at("volume=6.00dB") < at("aresample=192000:") && at("aresample=192000:") < at("alimiter="));
        assert!(at("alimiter=") < at("aresample=48000:") && at("aresample=48000:") < at("volume=-0.30dB"));
        assert!(c.contains("latency=1"));
        // フェードは切った後の長さ（56.5 秒）に合わせる
        assert!(c.ends_with("afade=t=in:st=0:d=0.5,afade=t=out:st=55.500:d=1"), "{c}");
        // 短い録音にはフェードを付けない。補正が無ければ後ろの volume も無い
        let short = render_chain(&keep(Overrides::default()), &pr, 3.0, 0.0, 0.0);
        assert!(!short.contains("afade") && short.matches("volume=").count() == 1, "{short}");
    }

    /// 32bit float の原本の 0 dBFS を超えるピークを、切らずに測る（ffmpeg が無ければ飛ばす）
    #[test]
    fn measure_keeps_float_peaks_above_full_scale() {
        if which("ffmpeg").is_none() {
            eprintln!("ffmpeg が無いので飛ばす");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("loud.wav");
        let out = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("sine=frequency=1000:sample_rate=48000:duration=3")
            .args(["-af", "volume=12dB", "-c:a", "pcm_f32le"])
            .arg(&wav)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        // sine の振幅は 1/8（-18 dBFS）なので、+12 dB で -6 dBFS。さらに volume で +12 dB 上げて +6 dBFS
        let m = measure(&wav, &["volume=12dB".into()]).unwrap();
        let tp = m.tp.unwrap();
        assert!((tp - 6.0).abs() < 0.5, "真のピーク {tp}");
    }

    #[test]
    fn filters_follow_the_preset() {
        let pr = Probe { duration: 10.0, sample_rate: 96000, channels: 4, mp3: false, float: false };
        let radio = plan::decide(profiles::get(RECEIVED).unwrap(), 10.0, &Overrides::default()).unwrap();
        let f = pre_filters(&radio, &pr, 10.0);
        assert_eq!(f[0], "aformat=channel_layouts=stereo");
        assert!(f.iter().any(|x| x.starts_with("highpass=f=80")));
        assert!(f.iter().any(|x| x.starts_with("lowpass=f=12000")));
        assert!(f.iter().any(|x| x.starts_with("acompressor=")));
        assert!(
            !pre_filters(&keep(Overrides::default()), &pr, 10.0).iter().any(|x| x.starts_with("acompressor"))
        );
        assert_eq!(output_sample_rate(&pr), 48000);
    }
}
