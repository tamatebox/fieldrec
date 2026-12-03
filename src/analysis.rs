//! 原本の測定（判断はしない）。20Hz 以下の音量を 100ms ごとに測り、大きな山（スパイク）の位置を残す。
//!
//! レコーダーを持つ・止めるときの接触は、20Hz 以下に孤立した大きな山として出る。
//! 風や低い音が続くと、録音の本体にも山が続けて出る。
//! どこを切るかは plan.rs が決める。原本は変わらないので、測った結果は DB に残して使い回す。

use std::io::Read;
use std::path::Path;
use std::process::Stdio;

use serde::{Deserialize, Serialize};

use crate::mastering::{Probe, low_priority};

/// 測り方を変えたら上げる。DB に残っている古い測定は測り直す
pub const VERSION: u32 = 1;
/// 1 フレームの長さ（秒）
pub const FRAME_S: f64 = 0.1;
/// 測るときのサンプルレート。20Hz 以下しか見ないので低くてよい（1 時間のステレオで 29MB を読むだけ）
const RATE: usize = 1000;
/// 20Hz 以下の RMS がこれを超えたフレームをスパイクとする（dBFS）。Zoom H1n の 22 本で決めた値
pub const SPIKE_DB: f64 = -35.0;
/// 頭と終わりの、スパイクの位置まで残す範囲（秒）
pub const EDGE_S: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub version: u32,
    /// 原本の長さ（秒）。デコードしたサンプルの数から出す。ヘッダの無い VBR の MP3 では、ffprobe の長さがずれる
    pub duration: f64,
    /// 頭から EDGE_S 秒までにあるスパイクのフレームの始まり（秒）
    pub head: Vec<f64>,
    /// 終わりの EDGE_S 秒にあるスパイクのフレームの始まり（秒、頭から数える）
    pub tail: Vec<f64>,
    /// それ以外（録音の本体）のスパイクのフレームの数
    pub mid: u32,
}

/// フレームごとの dB から、スパイクの位置をまとめる。
pub fn summarize(frames_db: &[f64], duration: f64) -> Analysis {
    let mut a = Analysis { version: VERSION, duration, head: vec![], tail: vec![], mid: 0 };
    for (i, &v) in frames_db.iter().enumerate() {
        if v <= SPIKE_DB {
            continue;
        }
        let t = (i as f64 * FRAME_S * 1000.0).round() / 1000.0;
        if t < EDGE_S {
            a.head.push(t);
        } else if t > duration - EDGE_S {
            a.tail.push(t);
        } else {
            a.mid += 1;
        }
    }
    a
}

/// 全チャンネルをまとめた RMS（dBFS）。無音は -200。
fn rms_db(sum_sq: f64, n: usize) -> f64 {
    if n == 0 || sum_sq <= 0.0 { -200.0 } else { 10.0 * (sum_sq / n as f64).log10() }
}

/// f32（リトルエンディアン、チャンネルは交互）を読み、frame 個ずつの RMS と、読んだ値の数を返す。
/// 最後の半端なフレームは RMS には入れない。
fn frames_from(mut r: impl Read, frame: usize) -> std::io::Result<(Vec<f64>, u64)> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry: Vec<u8> = Vec::with_capacity(4);
    let (mut sum, mut n) = (0.0f64, 0usize);
    let mut total: u64 = 0;
    loop {
        let got = r.read(&mut buf)?;
        if got == 0 {
            break;
        }
        let mut bytes = &buf[..got];
        // 4 バイトの途中で切れた分を前の残りとつなぐ
        if !carry.is_empty() {
            let need = 4 - carry.len();
            let take = need.min(bytes.len());
            carry.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if carry.len() < 4 {
                continue;
            }
            let x = f32::from_le_bytes([carry[0], carry[1], carry[2], carry[3]]) as f64;
            carry.clear();
            sum += x * x;
            n += 1;
            total += 1;
            if n == frame {
                out.push(rms_db(sum, n));
                (sum, n) = (0.0, 0);
            }
        }
        let (whole, rest) = bytes.as_chunks::<4>();
        for c in whole {
            let x = f32::from_le_bytes(*c) as f64;
            sum += x * x;
            n += 1;
            total += 1;
            if n == frame {
                out.push(rms_db(sum, n));
                (sum, n) = (0.0, 0);
            }
        }
        carry.extend_from_slice(rest);
    }
    Ok((out, total))
}

/// 原本を測る。3 チャンネル以上は、マスタリングと同じくステレオにまとめてから測る。
/// 録音の長さもここで決める（デコードした長さ。ジャンルにかかわらず測る）。
pub fn analyze(src: &Path, pr: &Probe) -> Result<Analysis, String> {
    let mut filters = Vec::new();
    if pr.channels > 2 {
        filters.push("aformat=channel_layouts=stereo".to_string());
    }
    // 24dB/oct で 20Hz より上を落としてから、低いレートにする
    filters.push("lowpass=f=20:poles=2,lowpass=f=20:poles=2".into());
    filters.push(format!("aresample={RATE}"));
    let channels = pr.channels.min(2) as usize;

    let mut cmd = low_priority("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-i"])
        .arg(src)
        .args(["-map", "0:a:0", "-vn", "-af", &filters.join(",")])
        .args(["-ac", &channels.to_string(), "-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("原本の測定を起動できません: {e}"))?;
    // stderr を読まずにおくと、壊れたファイルでエラーが大量に出たときに ffmpeg が書けずに止まり、
    // 処理のスレッドも止まる。終わるまで別のスレッドで読んでおく
    let mut stderr = child.stderr.take().ok_or("原本の測定の出力が取れません")?;
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let stdout = child.stdout.take().ok_or("原本の測定の出力が取れません")?;
    let frames = frames_from(stdout, RATE / 10 * channels);
    let status = child.wait().map_err(|e| format!("原本の測定が終わりません: {e}"))?;
    let err = errs.join().unwrap_or_default();
    if !status.success() {
        let tail: String = err.trim().chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("原本の測定に失敗しました: {tail}"));
    }
    let (frames, total) = frames.map_err(|e| format!("原本の測定の出力が読めません: {e}"))?;
    let duration = (total as f64 / channels as f64 / RATE as f64 * 1000.0).round() / 1000.0;
    if duration <= 0.0 {
        return Err("音声が入っていません".into());
    }
    Ok(summarize(&frames, duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    /// 1 バイトずつしか返さない読み手（4 バイトの途中で切れる場合）
    struct Trickle(Vec<u8>, usize);
    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1 >= self.0.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.0[self.1];
            self.1 += 1;
            Ok(1)
        }
    }

    #[test]
    fn frames_are_rms_over_all_channels() {
        // 2 チャンネル × 2 サンプルで 1 フレーム。0.5 と -0.5 の RMS は -6.02 dB。半端は捨てる
        let data = bytes(&[0.5, -0.5, 0.5, -0.5, 0.0, 0.0, 0.0, 0.0, 0.1]);
        let (f, total) = frames_from(&data[..], 4).unwrap();
        assert_eq!((f.len(), total), (2, 9));
        assert!((f[0] + 6.0206).abs() < 1e-3, "{f:?}");
        assert_eq!(f[1], -200.0);
        assert_eq!(frames_from(Trickle(data, 0), 4).unwrap(), (f, 9));
    }

    #[test]
    fn spikes_are_sorted_into_head_tail_and_body() {
        // 60 秒、0.1 秒ごと。頭 0.3 秒・本体 30 秒・終わり 58.5 秒にスパイク
        let mut f = vec![-60.0; 600];
        f[3] = -20.0;
        f[300] = -30.0;
        f[585] = -10.0;
        f[100] = SPIKE_DB; // ちょうど -35 はスパイクではない
        let a = summarize(&f, 60.0);
        assert_eq!(a.head, vec![0.3]);
        assert_eq!(a.tail, vec![58.5]);
        assert_eq!(a.mid, 1);
        assert_eq!(a.version, VERSION);
    }
}
