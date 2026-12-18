//! Render camera clips with the synced recorder audio laid in: the video is
//! copied untouched (no re-encode) and each recorder becomes its own audio
//! track, cut to the clip's in and out points. Silence fills any part of the
//! clip a recorder didn't cover. Camera audio can be kept as extra tracks.
//! Or, instead of a MOV, just the recorder audio for each clip as a
//! Broadcast WAV stamped with the clip's start timecode.

use crate::export::scratch_to_strip;
use crate::media;
use crate::model::Track;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

/// Output sample rate for every audio track (the editing standard).
pub const SAMPLE_RATE: u32 = 48000;
/// Overlaps shorter than this (seconds) aren't worth a track.
const MIN_OVERLAP: f64 = 0.05;

/// A piece of one recorder file placed in the clip.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub path: String,
    /// Where in the recorder file the piece starts (s).
    pub seek: f64,
    /// Where in the camera clip it starts (s).
    pub at: f64,
    pub length: f64,
}

/// One audio track of the output: non-overlapping pieces from one recorder lane.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioOut {
    pub title: String,
    pub segments: Vec<Segment>,
}

/// What gets written for each camera clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The clip's picture (copied) with the recorder audio as its tracks.
    Mov,
    /// Recorder audio only: one WAV, each recorder in its own channels.
    Wav,
}

impl Kind {
    fn ext(self) -> &'static str {
        match self {
            Kind::Mov => "mov",
            Kind::Wav => "wav",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub source: String,
    pub name: String,
    pub duration: f64,
    pub timecode: Option<String>,
    pub frame_rate: Option<f64>,
    pub recorders: Vec<AudioOut>,
    pub keep_camera_audio: bool,
    /// Camera audio channels (0-based, across streams) the user removed.
    pub removed_camera_channels: Vec<u32>,
}

/// Which camera clips get rendered and with what. Only synced camera clips
/// that a synced recorder overlaps. `strip`: leave camera audio out where a
/// recorder covers at least half the clip (as the XML export does).
pub fn plan(tracks: &[Track], strip: bool) -> Vec<Job> {
    let stripped = if strip { scratch_to_strip(tracks) } else { Default::default() };
    let mut jobs = vec![];
    for (cam_track, cam) in tracks.iter().filter(|t| t.is_video).flat_map(|t| t.clips.iter().map(move |c| (t, c))) {
        if !cam.synced || cam.excluded || cam.duration <= 0.0 {
            continue;
        }
        let (vs, ve) = (cam.offset, cam.offset + cam.duration);
        let mut recorders = vec![];
        for t in tracks.iter().filter(|t| !t.is_video) {
            let mut segs: Vec<Segment> = t
                .clips
                .iter()
                .filter(|r| r.synced && !r.excluded && r.audio_note.as_deref() != Some("no audio track"))
                .filter_map(|r| {
                    let (rs, re) = (r.offset, r.offset + r.duration);
                    let (s, e) = (vs.max(rs), ve.min(re));
                    (e - s >= MIN_OVERLAP).then(|| Segment { path: r.path.clone(), seek: s - rs, at: s - vs, length: e - s })
                })
                .collect();
            segs.sort_by(|a, b| a.at.total_cmp(&b.at));
            // Pieces of one lane that overlap in time (e.g. two files of one
            // take) go on separate tracks rather than being summed
            let mut lanes: Vec<Vec<Segment>> = vec![];
            for s in segs {
                match lanes.iter_mut().find(|l| l.last().is_some_and(|p| p.at + p.length <= s.at + 1e-6)) {
                    Some(l) => l.push(s),
                    None => lanes.push(vec![s]),
                }
            }
            let n = lanes.len();
            for (i, segments) in lanes.into_iter().enumerate() {
                let title = if n > 1 { format!("{} {}", t.display_name, i + 1) } else { t.display_name.clone() };
                recorders.push(AudioOut { title, segments });
            }
        }
        if recorders.is_empty() {
            continue;
        }
        jobs.push(Job {
            source: cam.path.clone(),
            name: cam.name.clone(),
            duration: cam.duration,
            timecode: cam.has_timecode.then(|| cam.timecode.clone()),
            frame_rate: cam.frame_rate,
            recorders,
            keep_camera_audio: !stripped.contains(&cam.path),
            removed_camera_channels: cam_track.removed_channels.clone(),
        });
    }
    jobs
}

/// "C70_690.MXF" -> "C70_690_synced.mov" (or .wav)
pub fn output_name(source_name: &str, kind: Kind) -> String {
    let stem = Path::new(source_name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{stem}_synced.{}", kind.ext())
}

/// Samples since midnight at `sr` for a start timecode ("01:00:00:00", or
/// drop-frame "01:00:00;00"), for a Broadcast WAV's time reference.
pub fn timecode_samples(tc: &str, fps: f64, sr: u32) -> Option<u64> {
    let drop = tc.contains(';');
    let p: Vec<u64> = tc.split([':', ';', '.']).map(|x| x.trim().parse().ok()).collect::<Option<_>>()?;
    let [h, m, sec, f] = p[..] else { return None };
    let nominal = fps.round().max(1.0) as u64;
    let mut frames = ((h * 60 + m) * 60 + sec) * nominal + f;
    if drop && nominal % 30 == 0 {
        // Drop-frame skips 2 (4 at 59.94) frame numbers each minute but every tenth
        let d = nominal / 15;
        let mins = h * 60 + m;
        frames -= d * (mins - mins / 10);
    }
    // NTSC rates run 1000/1001 slow: frame n is at n * 1001 / (nominal * 1000) s
    let real = if (fps - nominal as f64).abs() > 0.001 { frames as f64 * 1001.0 / (nominal as f64 * 1000.0) } else { frames as f64 / fps };
    Some((real * sr as f64).round() as u64)
}

fn secs(v: f64) -> String {
    format!("{:.6}", v.max(0.0))
}

/// FFmpeg arguments (after the program name) to render `job` into `out`.
/// `lead`: how far the camera's audio starts after its video (s), so the
/// recorder lines up with the picture as the sync heard it.
/// `camera_streams`: channel count of each of the camera clip's audio
/// streams (MOV only). `channels`: channel count of each recorder file's
/// first audio stream (needed to merge them into one WAV; unused for MOV).
pub fn ffmpeg_args(job: &Job, kind: Kind, out: &str, lead: f64, camera_streams: &[u32], channels: &HashMap<String, u32>) -> Vec<String> {
    let mut a: Vec<String> = ["-v", "error", "-nostdin", "-y", "-i", &job.source].iter().map(|s| s.to_string()).collect();
    // One input per recorder file
    let mut files: Vec<&str> = vec![];
    for s in job.recorders.iter().flat_map(|r| &r.segments) {
        if !files.contains(&s.path.as_str()) {
            files.push(&s.path);
        }
    }
    for f in &files {
        a.extend(["-i".into(), f.to_string()]);
    }
    let dur = secs(job.duration);
    let mut graph = vec![];
    for (ri, r) in job.recorders.iter().enumerate() {
        let mut labels = String::new();
        for (si, s) in r.segments.iter().enumerate() {
            let input = 1 + files.iter().position(|f| *f == s.path).unwrap();
            // Where it lands in the picture; anything before the picture starts is cut
            let at = s.at + lead;
            let early = (-at).max(0.0);
            let delay = (at.max(0.0) * SAMPLE_RATE as f64).round() as u64;
            let label = format!("r{ri}s{si}");
            graph.push(format!(
                "[{input}:a:0]atrim=start={}:duration={},asetpts=PTS-STARTPTS,aresample={SAMPLE_RATE},adelay=delays={delay}S:all=1[{label}]",
                secs(s.seek + early),
                secs((s.length - early).max(0.001))
            ));
            labels.push_str(&format!("[{label}]"));
        }
        let joined = if r.segments.len() > 1 {
            format!("{labels}amix=inputs={}:duration=longest:normalize=0,", r.segments.len())
        } else {
            labels
        };
        // One sample format for all, so recorders can be merged into one file
        let layout = if kind == Kind::Wav {
            let n = r.segments.iter().map(|s| channels.get(&s.path).copied().unwrap_or(1)).max().unwrap_or(1).max(1);
            format!(":channel_layouts={n}c")
        } else {
            String::new()
        };
        graph.push(format!("{joined}apad=whole_dur={dur},atrim=end={dur},aformat=sample_fmts=s32:sample_rates={SAMPLE_RATE}{layout}[r{ri}]"));
    }
    if kind == Kind::Wav {
        // One file, each recorder in its own channels
        let n = job.recorders.len();
        if n > 1 {
            let ins: String = (0..n).map(|i| format!("[r{i}]")).collect();
            graph.push(format!("{ins}amerge=inputs={n}[wav]"));
        } else {
            graph.push("[r0]anull[wav]".into());
        }
        a.extend(["-filter_complex".into(), graph.join(";"), "-map".into(), "[wav]".into()]);
        a.extend(["-c:a".into(), "pcm_s24le".into(), "-ar".into(), SAMPLE_RATE.to_string()]);
        let names: Vec<&str> = job.recorders.iter().map(|r| r.title.as_str()).collect();
        a.extend(["-metadata".into(), format!("description={} · {}", job.name, names.join(", "))]);
        a.extend(["-metadata".into(), "originator=ShotSynq".into()]);
        let tr = job.timecode.as_deref().and_then(|tc| timecode_samples(tc, job.frame_rate.unwrap_or(25.0), SAMPLE_RATE));
        a.extend(["-metadata".into(), format!("time_reference={}", tr.unwrap_or(0))]);
        a.extend(["-write_bext".into(), "1".into(), "-rf64".into(), "auto".into()]);
        a.extend(["-t".into(), dur, "-f".into(), "wav".into(), out.into()]);
        return a;
    }
    // Camera audio: whole streams where every channel is kept, only the kept
    // channels where some were removed, nothing where all were
    let mut cam_maps: Vec<String> = vec![];
    if job.keep_camera_audio {
        let mut first = 0u32;
        for (si, &n) in camera_streams.iter().enumerate() {
            let kept: Vec<u32> = (0..n).filter(|k| !job.removed_camera_channels.contains(&(first + k))).collect();
            first += n;
            if kept.len() == n as usize {
                cam_maps.push(format!("0:a:{si}"));
            } else if !kept.is_empty() {
                let pan: String = kept.iter().enumerate().map(|(o, k)| format!("|c{o}=c{k}")).collect();
                graph.push(format!("[0:a:{si}]pan={}c{pan}[cam{si}]", kept.len()));
                cam_maps.push(format!("[cam{si}]"));
            }
        }
    }
    a.extend(["-filter_complex".into(), graph.join(";")]);
    a.extend(["-map".into(), "0:v:0".into()]);
    for ri in 0..job.recorders.len() {
        a.extend(["-map".into(), format!("[r{ri}]")]);
    }
    let cam = cam_maps.len();
    for m in cam_maps {
        a.extend(["-map".into(), m]);
    }
    // Keep every tag of the source, not only those MOV has names for: MXF
    // keeps its make/model (company_name, product_name), recording date and
    // clip names, so the file reads back as the same camera
    a.extend(["-map_metadata".into(), "0".into(), "-movflags".into(), "use_metadata_tags".into(), "-c:v".into(), "copy".into()]);
    a.extend(["-c:a".into(), "pcm_s24le".into(), "-ar".into(), SAMPLE_RATE.to_string()]);
    for (i, r) in job.recorders.iter().enumerate() {
        a.extend([format!("-metadata:s:a:{i}"), format!("title={}", r.title)]);
        a.extend([format!("-metadata:s:a:{i}"), format!("handler_name={}", r.title)]);
    }
    for ci in 0..cam {
        let i = job.recorders.len() + ci;
        a.extend([format!("-metadata:s:a:{i}"), "title=Camera Audio".into()]);
        a.extend([format!("-metadata:s:a:{i}"), "handler_name=Camera Audio".into()]);
    }
    if let Some(tc) = &job.timecode {
        a.extend(["-metadata:s:v:0".into(), format!("timecode={tc}")]);
    }
    a.extend(["-t".into(), dur, "-f".into(), "mov".into(), out.into()]);
    a
}

fn start_time(stream: Option<&serde_json::Value>) -> f64 {
    stream.and_then(|s| s["start_time"].as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0)
}

/// A free name in `dir`: "x_synced.mov", then "x_synced (2).mov"…
fn free_path(dir: &Path, name: &str, ext: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let stem = name.trim_end_matches(&format!(".{ext}"));
    (2..).map(|n| dir.join(format!("{stem} ({n}).{ext}"))).find(|p| !p.exists()).unwrap()
}

#[derive(Debug, Default)]
pub struct Report {
    pub written: Vec<String>,
    /// (clip name, why)
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

/// Render every job into `dir`. `progress(index, total, name, fraction)` is
/// called as each clip goes, `fraction` being how far through that clip
/// (0..1). Never overwrites: existing names get " (2)".
pub fn render(jobs: &[Job], kind: Kind, dir: &Path, progress: &dyn Fn(usize, usize, &str, f64), cancel: &AtomicBool) -> Report {
    let mut rep = Report::default();
    for (i, job) in jobs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            rep.cancelled = true;
            break;
        }
        progress(i, jobs.len(), &job.name, 0.0);
        let clip_progress = |f: f64| progress(i, jobs.len(), &job.name, f);
        match render_one(job, kind, dir, cancel, &clip_progress) {
            Ok(Some(p)) => rep.written.push(p),
            Ok(None) => {
                rep.cancelled = true;
                break;
            }
            Err(e) => rep.failed.push((job.name.clone(), e)),
        }
    }
    rep
}

fn render_one(job: &Job, kind: Kind, dir: &Path, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<Option<String>, String> {
    let info = media::probe(&job.source)?;
    let streams: Vec<&serde_json::Value> = info["streams"].as_array().into_iter().flatten().collect();
    let video = streams.iter().find(|s| s["codec_type"] == "video").copied();
    if video.is_none() {
        return Err("no video stream".into());
    }
    let cam_audio: Vec<_> = streams.iter().filter(|s| s["codec_type"] == "audio").copied().collect();
    let lead = cam_audio.first().map(|a| start_time(Some(a)) - start_time(video)).unwrap_or(0.0);
    let out = free_path(dir, &output_name(&job.name, kind), kind.ext());
    let part = out.with_extension(format!("{}.part", kind.ext()));
    let mut channels = HashMap::new();
    if kind == Kind::Wav {
        for s in job.recorders.iter().flat_map(|r| &r.segments) {
            if !channels.contains_key(&s.path) {
                let info = media::probe(&s.path)?;
                let n = info["streams"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|st| st["codec_type"] == "audio")
                    .and_then(|st| st["channels"].as_u64())
                    .unwrap_or(1);
                channels.insert(s.path.clone(), n as u32);
            }
        }
    }
    let cam_channels: Vec<u32> = cam_audio.iter().map(|s| s["channels"].as_u64().unwrap_or(1) as u32).collect();
    let args = ffmpeg_args(job, kind, &part.to_string_lossy(), lead, &cam_channels, &channels);
    let mut child = media::command("ffmpeg")
        .args(["-progress", "pipe:1", "-nostats"])
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run ffmpeg: {e}"))?;
    let stderr = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            use std::io::Read;
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    // How far FFmpeg has got (µs of output written), from its progress lines
    let done_us = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let out_reader = child.stdout.take().map(|stdout| {
        let done_us = done_us.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<u64>().ok()) {
                    done_us.store(v, Ordering::Relaxed);
                }
            }
        })
    });
    let status = loop {
        if job.duration > 0.0 {
            progress((done_us.load(Ordering::Relaxed) as f64 / 1e6 / job.duration).clamp(0.0, 1.0));
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&part);
            return Ok(None);
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let err = err_reader.join().unwrap_or_default();
    if let Some(r) = out_reader {
        let _ = r.join();
    }
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        let msg = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").trim().to_string();
        return Err(msg);
    }
    std::fs::rename(&part, &out).map_err(|e| format!("Could not write {}: {e}", out.display()))?;
    Ok(Some(out.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Clip, Track};

    fn clip(path: &str, offset: f64, duration: f64, video: bool) -> Clip {
        Clip { path: path.into(), name: path.into(), offset, duration, synced: true, is_video: video, ..Default::default() }
    }

    fn track(name: &str, video: bool, clips: Vec<Clip>) -> Track {
        let mut t = Track::new(name.into(), String::new(), video, String::new());
        t.clips = clips;
        t
    }

    #[test]
    fn cuts_recorder_to_clip() {
        // Camera 10..40, recorder 5..25 then 30..100
        let tracks = vec![
            track("Cam", true, vec![clip("c.mov", 10.0, 30.0, true), clip("lonely.mov", 200.0, 5.0, true)]),
            track("Zoom", false, vec![clip("z1.wav", 5.0, 20.0, false), clip("z2.wav", 30.0, 70.0, false)]),
        ];
        let jobs = plan(&tracks, false);
        assert_eq!(jobs.len(), 1, "a clip no recorder covers isn't rendered");
        let j = &jobs[0];
        assert!(j.keep_camera_audio);
        assert_eq!(j.recorders.len(), 1);
        assert_eq!(
            j.recorders[0].segments,
            vec![
                Segment { path: "z1.wav".into(), seek: 5.0, at: 0.0, length: 15.0 },
                Segment { path: "z2.wav".into(), seek: 0.0, at: 20.0, length: 10.0 },
            ]
        );
    }

    #[test]
    fn overlapping_files_get_own_tracks_and_strip_follows_coverage() {
        let tracks = vec![
            track("Cam", true, vec![clip("c.mov", 0.0, 10.0, true)]),
            track("Tascam", false, vec![clip("a_S12.wav", 0.0, 10.0, false), clip("a_S34.wav", 0.0, 10.0, false)]),
            track("Lav", false, vec![clip("lav.wav", 2.0, 4.0, false)]),
        ];
        let j = &plan(&tracks, true)[0];
        let titles: Vec<_> = j.recorders.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Tascam 1", "Tascam 2", "Lav"]);
        assert!(!j.keep_camera_audio);
    }

    #[test]
    fn unsynced_recorders_ignored() {
        let mut z = clip("z.wav", 0.0, 10.0, false);
        z.synced = false;
        let tracks = vec![track("Cam", true, vec![clip("c.mov", 0.0, 10.0, true)]), track("Zoom", false, vec![z])];
        assert!(plan(&tracks, false).is_empty());
    }

    #[test]
    fn removed_camera_channels_left_out() {
        let mut cam = track("Cam", true, vec![clip("c.mxf", 0.0, 10.0, true)]);
        cam.removed_channels = vec![2, 3];
        let tracks = vec![cam, track("Zoom", false, vec![clip("z.wav", 0.0, 10.0, false)])];
        let j = &plan(&tracks, false)[0];
        assert_eq!(j.removed_camera_channels, vec![2, 3]);
        // C70 MXF: four mono streams; channels 3 and 4 go
        let a = ffmpeg_args(j, Kind::Mov, "o.mov", 0.0, &[1, 1, 1, 1], &HashMap::new());
        let maps: Vec<&str> = a.windows(2).filter(|w| w[0] == "-map").map(|w| w[1].as_str()).collect();
        assert_eq!(maps, ["0:v:0", "[r0]", "0:a:0", "0:a:1"]);
        // One 4-channel stream: keep channels 1 and 2 through pan
        let a = ffmpeg_args(j, Kind::Mov, "o.mov", 0.0, &[4], &HashMap::new());
        let graph = &a[a.iter().position(|x| x == "-filter_complex").unwrap() + 1];
        assert!(graph.ends_with("[0:a:0]pan=2c|c0=c0|c1=c1[cam0]"), "{graph}");
        assert!(a.contains(&"[cam0]".to_string()));
    }

    /// Needs ffmpeg on PATH: renders both camera layouts for real.
    #[test]
    #[ignore]
    fn ffmpeg_accepts_removed_channel_args() {
        let dir = std::env::temp_dir().join("shotsynq_remux_ch");
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[String]| media::command("ffmpeg").args(args).status().unwrap().success();
        let src = |name: &str, extra: &[&str]| {
            let p = dir.join(name);
            let mut a: Vec<String> = ["-v", "error", "-y", "-f", "lavfi", "-i", "color=s=160x120:d=2", "-f", "lavfi", "-i", "sine=d=2"]
                .iter().map(|s| s.to_string()).collect();
            a.extend(extra.iter().map(|s| s.to_string()));
            a.push(p.to_string_lossy().into_owned());
            assert!(run(&a));
            p.to_string_lossy().into_owned()
        };
        let mono4 = src("m4.mov", &["-filter_complex", "[1:a]asplit=4[a][b][c][d]", "-map", "0:v", "-map", "[a]", "-map", "[b]", "-map", "[c]", "-map", "[d]", "-c:v", "mpeg4", "-c:a", "pcm_s16le", "-t", "2"]);
        let quad = src("q4.mov", &["-filter_complex", "[1:a]pan=4c|c0=c0|c1=c0|c2=c0|c3=c0[a]", "-map", "0:v", "-map", "[a]", "-c:v", "mpeg4", "-c:a", "pcm_s16le", "-t", "2"]);
        let rec = src("r.wav", &["-map", "1:a", "-t", "2"]);
        for (cam, layout) in [(mono4, vec![1u32, 1, 1, 1]), (quad, vec![4])] {
            let mut ct = track("Cam", true, vec![clip(&cam, 0.0, 2.0, true)]);
            ct.removed_channels = vec![2, 3];
            let tracks = vec![ct, track("Zoom", false, vec![clip(&rec, 0.0, 2.0, false)])];
            let job = &plan(&tracks, false)[0];
            let out = dir.join("out.mov").to_string_lossy().into_owned();
            assert!(run(&ffmpeg_args(job, Kind::Mov, &out, 0.0, &layout, &HashMap::new())));
            let info = media::probe(&out).unwrap();
            let ch: u64 = info["streams"].as_array().unwrap().iter().filter(|s| s["codec_type"] == "audio").map(|s| s["channels"].as_u64().unwrap()).sum();
            assert_eq!(ch, 3, "recorder + two camera channels");
        }
        // A real render reports how far through the clip it is
        let tracks = vec![track("Cam", true, vec![clip(&dir.join("m4.mov").to_string_lossy(), 0.0, 2.0, true)]), track("Zoom", false, vec![clip(&rec, 0.0, 2.0, false)])];
        let seen = std::sync::Mutex::new(vec![]);
        let out = dir.join("render");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let rep = render(&plan(&tracks, false), Kind::Mov, &out, &|_, _, _, f| seen.lock().unwrap().push(f), &AtomicBool::new(false));
        assert_eq!(rep.written.len(), 1, "{:?}", rep.failed);
        assert!(seen.lock().unwrap().iter().any(|&f| f > 0.5), "{:?}", seen.lock().unwrap());
    }

    /// Needs ffmpeg on PATH: a rendered MXF keeps what ShotSynq reads from
    /// it (device, timecode, recording date).
    #[test]
    #[ignore]
    fn render_keeps_camera_metadata() {
        let dir = std::env::temp_dir().join("shotsynq_remux_meta");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("C70_001.MXF").to_string_lossy().into_owned();
        let rec = dir.join("r.wav").to_string_lossy().into_owned();
        let ok = |a: &[&str]| assert!(media::command("ffmpeg").args(a).status().unwrap().success());
        ok(&["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1920x1080:r=25:d=2", "-f", "lavfi", "-i", "sine=d=2", "-f", "lavfi", "-i", "sine=f=900:d=2",
             "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "mpeg2video", "-c:a", "pcm_s24le", "-ar", "48000",
             "-timecode", "01:02:03:04", "-metadata", "creation_time=2026-12-01T10:00:00Z", &src]);
        ok(&["-v", "error", "-y", "-f", "lavfi", "-i", "sine=d=2", &rec]);
        let mut cam = media::load_metadata(&src).unwrap();
        cam.synced = true;
        let mut r = clip(&rec, 0.0, 2.0, false);
        r.duration = cam.duration;
        let tracks = vec![track("Cam", true, vec![cam.clone()]), track("Zoom", false, vec![r])];
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let rep = render(&plan(&tracks, false), Kind::Mov, &out, &|_, _, _, _| {}, &AtomicBool::new(false));
        assert_eq!(rep.written.len(), 1, "{:?}", rep.failed);
        let back = media::load_metadata(&rep.written[0]).unwrap();
        assert!(cam.device.is_some());
        assert_eq!(back.device, cam.device);
        assert_eq!(back.timecode, "01:02:03:04");
        assert_eq!(back.rec_start, cam.rec_start);
        assert_eq!(back.frame_rate, cam.frame_rate);
    }

    #[test]
    fn names() {
        assert_eq!(output_name("C70_690.MXF", Kind::Mov), "C70_690_synced.mov");
        assert_eq!(output_name("C70_690.MXF", Kind::Wav), "C70_690_synced.wav");
    }

    #[test]
    fn bwf_time_reference() {
        assert_eq!(timecode_samples("01:00:00:00", 25.0, 48000), Some(3600 * 48000));
        assert_eq!(timecode_samples("00:00:01:12", 25.0, 48000), Some(48000 + 12 * 1920));
        // Drop-frame 00:10:00;00 is exactly 17982 frames = 599.9994 s
        assert_eq!(timecode_samples("00:10:00;00", 29.97, 48000), Some((17982.0 * 1001.0 / 30000.0 * 48000.0f64).round() as u64));
        // Drop-frame 01:00:00;00 ≈ one real hour
        let s = timecode_samples("01:00:00;00", 29.97, 48000).unwrap() as f64 / 48000.0;
        assert!((s - 3600.0).abs() < 0.01, "{s}");
        assert_eq!(timecode_samples("nonsense", 25.0, 48000), None);
    }
}
