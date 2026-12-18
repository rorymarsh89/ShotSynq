//! FFprobe/FFmpeg access. Port of ingestor.py.

use crate::engine;
use crate::model::{Clip, Features};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

pub const SYNC_SAMPLE_RATE: u32 = 16000;
const WAVEFORM_BARS: usize = 300;

/// Locate ffmpeg/ffprobe: $SYNCUP_FFMPEG_DIR, then beside the app, then (Linux
/// packages) the app's own lib folder, then PATH.
pub fn tool_path(name: &str) -> PathBuf {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    if let Ok(dir) = std::env::var("SYNCUP_FFMPEG_DIR") {
        let p = Path::new(&dir).join(&exe);
        if p.exists() {
            return p;
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let p = dir.join(&exe);
            if p.exists() {
                return p;
            }
            // The .deb and AppImage keep ShotSynq's FFmpeg in usr/lib/ShotSynq,
            // beside usr/bin/shotsynq, so it never clashes with a system FFmpeg
            #[cfg(target_os = "linux")]
            {
                let p = dir.join("../lib/ShotSynq").join(&exe);
                if p.exists() {
                    return p;
                }
            }
        }
    }
    PathBuf::from(exe)
}

pub(crate) fn command(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(tool_path(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

pub fn check_tools() -> Result<(), String> {
    for t in ["ffmpeg", "ffprobe"] {
        let ok = command(t).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status();
        if !matches!(ok, Ok(s) if s.success()) {
            return Err(format!("{t} not found. It should sit beside the ShotSynq app or be on PATH."));
        }
    }
    Ok(())
}

// ── Probe ────────────────────────────────────────────────────────────────────

pub fn probe(path: &str) -> Result<Value, String> {
    let out = command("ffprobe")
        .args(["-v", "quiet", "-print_format", "json", "-show_streams", "-show_format", path])
        .output()
        .map_err(|e| format!("Could not run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("FFprobe could not read file: {path}"));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("Bad ffprobe output: {e}"))
}

fn streams(info: &Value) -> impl Iterator<Item = &Value> {
    info["streams"].as_array().into_iter().flatten()
}

fn kind<'a>(info: &'a Value, k: &'a str) -> impl Iterator<Item = &'a Value> {
    streams(info).filter(move |s| s["codec_type"] == k)
}

fn video(info: &Value) -> Option<&Value> {
    kind(info, "video").next()
}

fn frame_rate(info: &Value) -> Option<f64> {
    let fr = video(info)?["r_frame_rate"].as_str().unwrap_or("25/1");
    let (n, d) = fr.split_once('/')?;
    let v = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
    Some((v * 1000.0).round() / 1000.0)
}

fn audio_channels(info: &Value) -> u32 {
    let total: u64 = kind(info, "audio").map(|s| s["channels"].as_u64().unwrap_or(1)).sum();
    total.max(1) as u32
}

fn tag<'a>(tags: &'a Value, key: &str) -> Option<&'a str> {
    tags.get(key)
        .or_else(|| tags.get(key.to_uppercase()))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// Start timecode, if the file carries one.
fn timecode(info: &Value) -> Option<String> {
    if let Some(t) = tag(&info["format"]["tags"], "timecode") {
        return Some(t.to_string());
    }
    for s in streams(info) {
        if let Some(t) = tag(&s["tags"], "timecode") {
            return Some(t.to_string());
        }
    }
    None
}

fn creation_time(info: &Value) -> Option<String> {
    let ft = &info["format"]["tags"];
    for k in ["creation_time", "com.apple.quicktime.creationdate", "date"] {
        if let Some(v) = tag(ft, k) {
            return Some(v.to_string());
        }
    }
    for s in streams(info) {
        for k in ["creation_time", "date"] {
            if let Some(v) = tag(&s["tags"], k) {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn fingerprint(info: &Value) -> String {
    let ch = audio_channels(info);
    if let Some(v) = video(info) {
        let codec = v["codec_name"].as_str().unwrap_or("unknown");
        let w = v["width"].as_u64().unwrap_or(1920);
        let h = v["height"].as_u64().unwrap_or(1080);
        let fps = frame_rate(info).unwrap_or(0.0);
        format!("video_{codec}_{w}x{h}_{}fps_{ch}ch", crate::model::py_float(fps))
    } else {
        let sr = kind(info, "audio").next().and_then(|s| s["sample_rate"].as_str()).unwrap_or("0");
        format!("audio_{sr}hz_{ch}ch")
    }
}

fn title_case(s: &str) -> String {
    let s = s.trim();
    if s.chars().any(|c| c.is_lowercase()) {
        return s.to_string();
    }
    // "CANON" -> "Canon"; brands styled in capitals stay that way
    if s.len() <= 3 || ["ARRI", "TASCAM"].contains(&s) {
        return s.to_string();
    }
    let mut c = s.chars();
    c.next().map(|f| f.to_string() + &c.as_str().to_lowercase()).unwrap_or_default()
}

/// Best-effort device name from container metadata, then filename conventions.
fn device_name(info: &Value, path: &str) -> Option<String> {
    let ft = &info["format"]["tags"];
    let pairs = [
        ("company_name", "product_name"),                         // MXF (Canon, Sony…)
        ("make", "model"),
        ("com.apple.quicktime.make", "com.apple.quicktime.model"), // iPhone
        ("manufacturer", "camera_type"),                          // Blackmagic RAW
    ];
    for (mk, md) in pairs {
        let make = tag(ft, mk).map(title_case);
        let model = tag(ft, md).map(|s| s.trim().to_string());
        match (make, model) {
            // "Blackmagic Design" + "Blackmagic Cinema Camera 6K": the model says it all
            (Some(a), Some(b))
                if b.to_lowercase().starts_with(&a.split_whitespace().next().unwrap_or("").to_lowercase()) =>
            {
                return Some(b)
            }
            (Some(a), Some(b)) => return Some(format!("{a} {b}")),
            (None, Some(b)) => return Some(b),
            _ => {}
        }
    }
    if let Some(o) = tag(ft, "originator") {
        // Broadcast WAV recorders write their model here
        return Some(o.trim().to_string());
    }
    if let Some(b) = tag(ft, "compatible_brands") {
        if b.contains("CAEP") {
            return Some("Canon".into());
        }
    }
    let name = Path::new(path).file_name()?.to_string_lossy().to_uppercase();
    for (prefix, brand) in [("TASCAM", "TASCAM"), ("ZOOM", "Zoom"), ("DJI", "DJI"), ("GOPR", "GoPro"), ("GX0", "GoPro"), ("GH0", "GoPro")] {
        if name.starts_with(prefix) {
            return Some(brand.into());
        }
    }
    None
}

/// When recording started (or, for some cameras, stopped): container creation
/// time, or for MXF the modification date. Lane logic allows for either.
fn recording_start(info: &Value) -> Option<f64> {
    let ft = &info["format"]["tags"];
    if let Some(t) = tag(ft, "com.apple.quicktime.creationdate").and_then(engine::parse_creation_time) {
        return Some(t);
    }
    if let Some(t) = creation_time(info).as_deref().and_then(engine::parse_creation_time) {
        return Some(t);
    }
    // MXF: Canon writes the clip start here; other makers may not. Lane
    // logic treats every timestamp as "start or end", so either works.
    tag(ft, "modification_date").and_then(engine::parse_creation_time)
}

pub fn load_metadata(path: &str) -> Result<Clip, String> {
    if !Path::new(path).exists() {
        return Err(format!("File not found: {path}"));
    }
    let info = probe(path)?;
    let v = video(&info);
    let duration = info["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    Ok(Clip {
        path: path.to_string(),
        name: Path::new(path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        duration,
        frame_rate: frame_rate(&info),
        timecode: timecode(&info).unwrap_or_else(|| "00:00:00:00".into()),
        has_timecode: timecode(&info).is_some(),
        creation_time: creation_time(&info),
        width: v.map(|v| v["width"].as_u64().unwrap_or(1920) as u32).unwrap_or(0),
        height: v.map(|v| v["height"].as_u64().unwrap_or(1080) as u32).unwrap_or(0),
        is_video: v.is_some(),
        num_audio_channels: audio_channels(&info),
        fingerprint: fingerprint(&info),
        device: device_name(&info, path),
        sample_rate: kind(&info, "audio").next().and_then(|s| s["sample_rate"].as_str()).and_then(|s| s.parse().ok()).unwrap_or(0),
        rec_start: recording_start(&info),
        audio_note: None,
        sync_tried: false,
        batch: 0,
        sync_note: None,
        manual: false,
        confirmed: false,
        excluded: false,
        device_lane: 0,
        pin: None,
        take_key: if v.is_none() { crate::model::take_key(&Path::new(path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()) } else { None },
        audio_loaded: false,
        load_error: None,
        waveform: vec![],
        channel_waveforms: vec![],
        features: None,
        offset: 0.0,
        synced: false,
        confidence: 0.0,
    })
}

// ── Audio ────────────────────────────────────────────────────────────────────

/// Decode one audio stream to mono f32 at `sr` (via 16-bit PCM, as the
/// Python version did through its temp WAV).
pub fn decode_audio(path: &str, stream: usize, sr: u32, limit_s: Option<f64>) -> Result<Vec<f32>, String> {
    let mut c = command("ffmpeg");
    c.args(["-v", "error", "-nostdin", "-i", path, "-map", &format!("0:a:{stream}"), "-ac", "1", "-ar", &sr.to_string(), "-vn"]);
    if let Some(t) = limit_s {
        c.args(["-t", &t.to_string()]);
    }
    c.args(["-f", "s16le", "-acodec", "pcm_s16le", "-"]);
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run ffmpeg: {e}"))?;
    let mut bytes = vec![];
    child.stdout.take().unwrap().read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("ffmpeg failed: {}", err.trim()));
    }
    Ok(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect())
}

fn quality(audio: &[f32], sr: u32) -> f64 {
    if audio.is_empty() {
        return 0.0;
    }
    let rms = (audio.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / audio.len() as f64).sqrt();
    let chunk = (sr as usize * 2).max(1);
    if audio.len() <= chunk {
        return rms;
    }
    let n_chunks = (audio.len() - chunk).div_ceil(chunk);
    if n_chunks < 2 {
        return rms;
    }
    let crms: Vec<f64> = (0..n_chunks)
        .map(|k| {
            let c = &audio[k * chunk..k * chunk + chunk];
            (c.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / c.len() as f64).sqrt()
        })
        .collect();
    let m = crms.iter().sum::<f64>() / crms.len() as f64;
    let dynamic = (crms.iter().map(|v| (v - m).powi(2)).sum::<f64>() / crms.len() as f64).sqrt();
    let peaks = audio.iter().filter(|&&v| (v as f64).abs() > rms * 3.0).count() as f64 / audio.len() as f64;
    rms * 0.3 + dynamic * 0.5 + peaks * 0.2
}

/// For files with several audio streams (e.g. 4 mono tracks in an MXF), pick
/// the one with the most useful sound, judged on its first 60 s.
fn best_stream(path: &str, n: usize, sr: u32) -> usize {
    if n <= 1 {
        return 0;
    }
    let scores: Vec<f64> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|i| s.spawn(move || decode_audio(path, i, sr, Some(60.0)).map(|a| quality(&a, sr)).unwrap_or(0.0)))
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or(0.0)).collect()
    });
    let mut best = 0;
    for (i, &s) in scores.iter().enumerate() {
        if s > scores[best] {
            best = i;
        }
    }
    best
}

pub fn waveform_peaks(audio: &[f32], bars: usize) -> Vec<f32> {
    if audio.is_empty() {
        return vec![0.0; bars];
    }
    let chunk = (audio.len() / bars).max(1);
    let peaks: Vec<f32> = (0..bars)
        .map(|i| {
            let s = (i * chunk).min(audio.len());
            let e = (s + chunk).min(audio.len());
            audio[s..e].iter().fold(0.0f32, |m, v| m.max(v.abs()))
        })
        .collect();
    // Scale to the clip's loud level ignoring rare spikes (99.5th percentile),
    // so a clap or bump doesn't flatten everything else, then lift quiet
    // passages slightly. Display only; sync is unaffected.
    let mut sorted: Vec<f32> = peaks.iter().copied().filter(|&p| p > 0.0).collect();
    if sorted.is_empty() {
        return vec![0.0; bars];
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let reference = sorted[((sorted.len() - 1) as f32 * 0.995) as usize].max(1e-6);
    peaks.iter().map(|p| (p / reference).min(1.0).powf(0.85)).collect()
}

const CHANNEL_SAMPLE_RATE: u32 = 4000;
const CHANNEL_BARS: usize = 200;

/// Every embedded channel (all audio streams side by side) at a low rate,
/// for the per-channel waveforms. Empty if the streams can't be merged.
fn decode_channels(path: &str, n_streams: usize, n_channels: usize) -> Vec<Vec<f32>> {
    let mut c = command("ffmpeg");
    c.args(["-v", "error", "-nostdin", "-i", path, "-vn"]);
    let sr = CHANNEL_SAMPLE_RATE.to_string();
    if n_streams > 1 {
        let ins: String = (0..n_streams).map(|i| format!("[0:a:{i}]")).collect();
        c.args(["-filter_complex", &format!("{ins}amerge=inputs={n_streams}[a]"), "-map", "[a]"]);
    } else {
        c.args(["-map", "0:a:0"]);
    }
    c.args(["-ar", &sr, "-f", "s16le", "-acodec", "pcm_s16le", "-"]);
    let out = match c.stdout(Stdio::piped()).stderr(Stdio::null()).output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => return vec![],
    };
    let mut chans = vec![Vec::with_capacity(out.len() / 2 / n_channels.max(1)); n_channels];
    for (i, b) in out.chunks_exact(2).enumerate() {
        chans[i % n_channels].push(i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0);
    }
    chans
}

/// Waveforms for several channels on one shared scale (the loudest
/// channel's), so a near-silent channel stays flat.
pub fn channel_peaks(chans: &[Vec<f32>], bars: usize) -> Vec<Vec<f32>> {
    let raw: Vec<Vec<f32>> = chans
        .iter()
        .map(|a| {
            if a.is_empty() {
                return vec![0.0; bars];
            }
            let chunk = (a.len() / bars).max(1);
            (0..bars)
                .map(|i| {
                    let s = (i * chunk).min(a.len());
                    let e = (s + chunk).min(a.len());
                    a[s..e].iter().fold(0.0f32, |m, v| m.max(v.abs()))
                })
                .collect()
        })
        .collect();
    let mut all: Vec<f32> = raw.iter().flatten().copied().filter(|&p| p > 0.0).collect();
    if all.is_empty() {
        return raw;
    }
    all.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let reference = all[((all.len() - 1) as f32 * 0.995) as usize].max(1e-6);
    raw.into_iter().map(|ch| ch.into_iter().map(|p| (p / reference).min(1.0).powf(0.85)).collect()).collect()
}

/// Decode audio, build the waveform and sync features. Audio isn't kept.
pub fn load_audio(clip: &mut Clip) -> Result<(), String> {
    let info = probe(&clip.path)?;
    let n_streams = kind(&info, "audio").count();
    if n_streams == 0 {
        clip.audio_note = Some("no audio track".into());
        clip.waveform = vec![0.0; WAVEFORM_BARS];
        clip.audio_loaded = true;
        return Ok(());
    }
    let n_channels = audio_channels(&info) as usize;
    let path = clip.path.clone();
    let (audio, chans) = std::thread::scope(|s| {
        // Per-channel waveforms are read alongside, for files with several
        let ch = s.spawn(|| if n_channels > 1 { channel_peaks(&decode_channels(&path, n_streams, n_channels), CHANNEL_BARS) } else { vec![] });
        let idx = best_stream(&path, n_streams, SYNC_SAMPLE_RATE);
        let audio = decode_audio(&path, idx, SYNC_SAMPLE_RATE, None);
        (audio, ch.join().unwrap_or_default())
    });
    let audio = audio?;
    clip.channel_waveforms = chans;
    // Below -60 dBFS throughout = nothing to match (muted or disconnected mic)
    let peak = audio.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak < 0.001 {
        clip.audio_note = Some("silent audio".into());
        clip.waveform = vec![0.0; WAVEFORM_BARS];
        clip.features = None;
        clip.audio_loaded = true;
        return Ok(());
    }
    clip.waveform = waveform_peaks(&audio, WAVEFORM_BARS);
    clip.features = engine::compute_features(&audio, SYNC_SAMPLE_RATE).map(Arc::new);
    if clip.features.is_none() {
        clip.audio_note = Some("too short to sync".into());
    }
    clip.audio_loaded = true;
    Ok(())
}

/// Features from an already-decoded buffer (tests/CLI).
pub fn features_for(audio: &[f32]) -> Option<Features> {
    engine::compute_features(audio, SYNC_SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_peaks_share_one_scale() {
        let loud: Vec<f32> = (0..8000).map(|i| (i as f32 * 0.05).sin() * 0.8).collect();
        let hiss: Vec<f32> = (0..8000).map(|i| if i % 2 == 0 { 0.002 } else { -0.002 }).collect();
        let p = channel_peaks(&[loud, hiss, vec![]], 50);
        assert!(p[0].iter().cloned().fold(0.0, f32::max) > 0.9);
        assert!(p[1].iter().cloned().fold(0.0, f32::max) < 0.02, "an almost empty channel stays flat");
        assert_eq!(p[2], vec![0.0; 50]);
    }

    /// Needs ffmpeg on PATH: a C70-style file with four mono streams, the
    /// last two silent.
    #[test]
    #[ignore]
    fn four_mono_streams_give_four_waveforms() {
        let dir = std::env::temp_dir().join("shotsynq_ch_test");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c70.mov");
        let st = command("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=c=black:s=320x240:d=3", "-f", "lavfi", "-i", "sine=f=440:d=3",
                   "-f", "lavfi", "-i", "sine=f=880:d=3", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
                   "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-map", "4:a", "-t", "3", "-c:v", "mpeg4", "-c:a", "pcm_s16le", "-ar", "48000"])
            .arg(&f)
            .status()
            .unwrap();
        assert!(st.success());
        let mut c = load_metadata(f.to_str().unwrap()).unwrap();
        assert_eq!(c.num_audio_channels, 4);
        load_audio(&mut c).unwrap();
        let max: Vec<f32> = c.channel_waveforms.iter().map(|w| w.iter().cloned().fold(0.0, f32::max)).collect();
        assert_eq!(max.len(), 4);
        assert!(max[0] > 0.5 && max[1] > 0.5 && max[2] < 0.01 && max[3] < 0.01, "{max:?}");
    }

    #[test]
    fn device_names() {
        let braw = serde_json::json!({"format": {"tags": {
            "manufacturer": "Blackmagic Design", "camera_type": "Blackmagic Cinema Camera 6K"}}});
        assert_eq!(device_name(&braw, "A001_C013.braw").as_deref(), Some("Blackmagic Cinema Camera 6K"));
        let c70 = serde_json::json!({"format": {"tags": {"company_name": "CANON", "product_name": "EOS C70"}}});
        assert_eq!(device_name(&c70, "x.mxf").as_deref(), Some("Canon EOS C70"));
        let iphone = serde_json::json!({"format": {"tags": {
            "com.apple.quicktime.make": "Apple", "com.apple.quicktime.model": "iPhone 15 Pro"}}});
        assert_eq!(device_name(&iphone, "IMG_1.MOV").as_deref(), Some("Apple iPhone 15 Pro"));
    }
}
