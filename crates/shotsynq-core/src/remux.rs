//! Render camera clips with the synced recorder audio laid in: the video is
//! copied untouched (no re-encode) and each recorder becomes its own audio
//! track, cut to the clip's in and out points. Silence fills any part of the
//! clip a recorder didn't cover. Camera audio can be kept as extra tracks.

use crate::export::scratch_to_strip;
use crate::media;
use crate::model::Track;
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

#[derive(Debug, Clone)]
pub struct Job {
    pub source: String,
    pub name: String,
    pub duration: f64,
    pub timecode: Option<String>,
    pub recorders: Vec<AudioOut>,
    pub keep_camera_audio: bool,
}

/// Which camera clips get rendered and with what. Only synced camera clips
/// that a synced recorder overlaps. `strip`: leave camera audio out where a
/// recorder covers at least half the clip (as the XML export does).
pub fn plan(tracks: &[Track], strip: bool) -> Vec<Job> {
    let stripped = if strip { scratch_to_strip(tracks) } else { Default::default() };
    let mut jobs = vec![];
    for cam in tracks.iter().filter(|t| t.is_video).flat_map(|t| &t.clips) {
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
            recorders,
            keep_camera_audio: !stripped.contains(&cam.path),
        });
    }
    jobs
}

/// "C70_690.MXF" -> "C70_690_synced.mov"
pub fn output_name(source_name: &str) -> String {
    let stem = Path::new(source_name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{stem}_synced.mov")
}

fn secs(v: f64) -> String {
    format!("{:.6}", v.max(0.0))
}

/// FFmpeg arguments (after the program name) to render `job` into `out`.
/// `lead`: how far the camera's audio starts after its video (s), so the
/// recorder lines up with the picture as the sync heard it.
pub fn ffmpeg_args(job: &Job, out: &str, lead: f64, camera_audio_streams: usize) -> Vec<String> {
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
        graph.push(format!("{joined}apad=whole_dur={dur},atrim=end={dur}[r{ri}]"));
    }
    a.extend(["-filter_complex".into(), graph.join(";")]);
    a.extend(["-map".into(), "0:v:0".into()]);
    for ri in 0..job.recorders.len() {
        a.extend(["-map".into(), format!("[r{ri}]")]);
    }
    let cam = if job.keep_camera_audio { camera_audio_streams } else { 0 };
    for ci in 0..cam {
        a.extend(["-map".into(), format!("0:a:{ci}")]);
    }
    a.extend(["-map_metadata".into(), "0".into(), "-c:v".into(), "copy".into()]);
    a.extend(["-c:a".into(), "pcm_s24le".into(), "-ar".into(), SAMPLE_RATE.to_string()]);
    for (i, r) in job.recorders.iter().enumerate() {
        a.extend([format!("-metadata:s:a:{i}"), format!("title={}", r.title)]);
        a.extend([format!("-metadata:s:a:{i}"), format!("handler_name={}", r.title)]);
    }
    for ci in 0..cam {
        let i = job.recorders.len() + ci;
        a.extend([format!("-metadata:s:a:{i}"), "title=Camera".into()]);
        a.extend([format!("-metadata:s:a:{i}"), "handler_name=Camera".into()]);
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
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let stem = name.trim_end_matches(".mov");
    (2..).map(|n| dir.join(format!("{stem} ({n}).mov"))).find(|p| !p.exists()).unwrap()
}

#[derive(Debug, Default)]
pub struct Report {
    pub written: Vec<String>,
    /// (clip name, why)
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

/// Render every job into `dir`. `progress(done, total, name)` is called
/// before each clip. Never overwrites: existing names get " (2)".
pub fn render(jobs: &[Job], dir: &Path, progress: &dyn Fn(usize, usize, &str), cancel: &AtomicBool) -> Report {
    let mut rep = Report::default();
    for (i, job) in jobs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            rep.cancelled = true;
            break;
        }
        progress(i, jobs.len(), &job.name);
        match render_one(job, dir, cancel) {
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

fn render_one(job: &Job, dir: &Path, cancel: &AtomicBool) -> Result<Option<String>, String> {
    let info = media::probe(&job.source)?;
    let streams: Vec<&serde_json::Value> = info["streams"].as_array().into_iter().flatten().collect();
    let video = streams.iter().find(|s| s["codec_type"] == "video").copied();
    if video.is_none() {
        return Err("no video stream".into());
    }
    let cam_audio: Vec<_> = streams.iter().filter(|s| s["codec_type"] == "audio").copied().collect();
    let lead = cam_audio.first().map(|a| start_time(Some(a)) - start_time(video)).unwrap_or(0.0);
    let out = free_path(dir, &output_name(&job.name));
    let part = out.with_extension("mov.part");
    let args = ffmpeg_args(job, &part.to_string_lossy(), lead, cam_audio.len());
    let mut child = media::command("ffmpeg")
        .args(&args)
        .stdout(Stdio::null())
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
    let status = loop {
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
    fn names() {
        assert_eq!(output_name("C70_690.MXF"), "C70_690_synced.mov");
    }
}
