//! Timeline export: FCP7 XML (Resolve / Premiere) and FCPXML. Port of exporter.py.
//! FCP7 output is serialised like Python's ElementTree (indent with two
//! spaces). FCPXML uses asset-clip/media-rep (valid 1.10).
//!
//! Mixed frame rates: the timeline runs at one rate (`ExportOptions::fps`, or
//! the rate most of the footage was shot at). Each file keeps its own rate,
//! with its own duration and timecode in its own frames, so the editor
//! conforms it (slow motion stays slow motion, 59.94 plays at real speed in a
//! 29.97 timeline). Positions on the timeline are in timeline frames.

use crate::fps::{self, Rate};
use crate::model::{natural_cmp, Clip, Track};
use std::collections::HashSet;

// ── Minimal XML tree with ElementTree-compatible serialisation ──────────────

pub struct El {
    tag: String,
    attrs: Vec<(String, String)>,
    text: Option<String>,
    children: Vec<El>,
}

impl El {
    pub fn new(tag: &str) -> Self {
        El { tag: tag.into(), attrs: vec![], text: None, children: vec![] }
    }
    fn attr(mut self, k: &str, v: impl Into<String>) -> Self {
        self.attrs.push((k.into(), v.into()));
        self
    }
    fn add(&mut self, child: El) -> &mut El {
        self.children.push(child);
        self.children.last_mut().unwrap()
    }
    fn sub(&mut self, tag: &str) -> &mut El {
        self.add(El::new(tag))
    }
    fn text(&mut self, tag: &str, t: impl Into<String>) {
        let mut e = El::new(tag);
        e.text = Some(t.into());
        self.children.push(e);
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out
    }

    fn write(&self, out: &mut String, level: usize) {
        out.push('<');
        out.push_str(&self.tag);
        for (k, v) in &self.attrs {
            out.push(' ');
            out.push_str(k);
            out.push_str("=\"");
            out.push_str(&esc_attr(v));
            out.push('"');
        }
        let has_text = self.text.as_deref().is_some_and(|t| !t.is_empty());
        if !has_text && self.children.is_empty() {
            out.push_str(" />");
            return;
        }
        out.push('>');
        if has_text {
            out.push_str(&esc_text(self.text.as_deref().unwrap()));
        }
        if !self.children.is_empty() {
            for c in &self.children {
                out.push('\n');
                out.push_str(&"  ".repeat(level + 1));
                c.write(out, level + 1);
            }
            out.push('\n');
            out.push_str(&"  ".repeat(level));
        }
        out.push_str("</");
        out.push_str(&self.tag);
        out.push('>');
    }
}

fn esc_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn esc_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\r', "&#13;")
        .replace('\n', "&#10;")
        .replace('\t', "&#09;")
}

// ── Helpers ──────────────────────────────────────────────────────────────────

pub type IdGen<'a> = &'a mut dyn FnMut() -> String;

pub fn random_id() -> String {
    uuid::Uuid::new_v4().to_string().to_uppercase()
}

/// A file's own rate. Audio files have none: they take the timeline's.
fn clip_rate(c: &Clip, seq: Rate) -> Rate {
    c.frame_rate.filter(|_| c.is_video).filter(|&f| f > 1.0).map(Rate::of).unwrap_or(seq)
}

fn rate_el(parent: &mut El, r: Rate) {
    let e = parent.sub("rate");
    e.text("timebase", r.timebase.to_string());
    e.text("ntsc", tf(r.ntsc));
}

/// FCPXML format name, for the common sizes and rates; others go without
/// one and FCP reads the size and frame duration.
fn fcpxml_format_name(w: u32, h: u32, r: Rate) -> Option<String> {
    let size = match (w, h) {
        (1920, 1080) => "1080p".to_string(),
        (1280, 720) => "720p".to_string(),
        (3840, 2160) | (4096, 2160) => format!("{w}x{h}p"),
        _ => return None,
    };
    let rate = match (r.timebase, r.ntsc) {
        (24, true) => "2398",
        (30, true) => "2997",
        (60, true) => "5994",
        (24 | 25 | 30 | 50 | 60, false) => "",
        _ => return None,
    };
    let rate = if rate.is_empty() { r.timebase.to_string() } else { rate.to_string() };
    if size == "720p" && r.timebase < 50 {
        return None;
    }
    Some(format!("FFVideoFormat{size}{rate}"))
}

fn tf(b: bool) -> &'static str {
    if b { "TRUE" } else { "FALSE" }
}

/// file://localhost/ URL, percent-encoded like Python's quote(safe="/:").
pub fn make_url(path: &str) -> String {
    let abs = std::path::absolute(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or(path.to_string());
    let forward = abs.replace('\\', "/");
    let mut enc = String::new();
    for b in forward.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "_.-~/:".contains(c) {
            enc.push(c);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    // Windows paths start "C:/", POSIX paths already start "/": join them so
    // both give a single slash after the host ("file://localhost/home/...").
    if enc.starts_with('/') {
        format!("file://localhost{enc}")
    } else {
        format!("file://localhost/{enc}")
    }
}

struct Ch {
    source: usize,
    depth: u32,
    layout: &'static str,
}

fn channels(c: &Clip) -> Vec<Ch> {
    let n = c.num_audio_channels as usize;
    (0..n)
        .map(|i| Ch { source: i + 1, depth: if n > 2 { 24 } else { 16 }, layout: if n == 2 { "stereo" } else { "mono" } })
        .collect()
}

/// The source file, at its own frame rate.
fn file_element(file_id: &str, c: &Clip, seq: Rate) -> El {
    let r = clip_rate(c, seq);
    let mut f = El::new("file").attr("id", file_id);
    f.text("name", &c.name);
    rate_el(&mut f, r);
    let dur = r.frames(c.duration);
    f.text("duration", dur.to_string());
    let media = f.sub("media");
    if c.is_video {
        let v = media.sub("video");
        let sc = v.sub("samplecharacteristics");
        sc.text("width", c.width.to_string());
        sc.text("height", c.height.to_string());
        sc.text("anamorphic", "FALSE");
        sc.text("pixelaspectratio", "square");
        v.text("duration", dur.to_string());
    }
    for ch in channels(c) {
        let a = media.sub("audio");
        a.text("channelcount", "1");
        let sc = a.sub("samplecharacteristics");
        sc.text("depth", ch.depth.to_string());
        sc.text("samplerate", "48000");
        a.text("layout", ch.layout);
        let ac = a.sub("audiochannel");
        ac.text("sourcechannel", ch.source.to_string());
    }
    let tc = f.sub("timecode");
    rate_el(tc, r);
    tc.text("string", &c.timecode);
    let (frame, drop) = fps::timecode_frames(&c.timecode, r).unwrap_or((0, false));
    tc.text("frame", frame.to_string());
    tc.text("displayformat", if drop { "DF" } else { "NDF" });
    f.text("pathurl", make_url(&c.path));
    f
}

fn link(parent: &mut El, media: &str, track: impl ToString, clip: impl ToString, group: impl ToString, r: &str) {
    let l = parent.sub("link");
    l.text("mediatype", media);
    l.text("trackindex", track.to_string());
    l.text("clipindex", clip.to_string());
    l.text("groupindex", group.to_string());
    l.text("linkclipref", r);
}

/// Where unsynced clips go: at the end of their own track, all tracks
/// starting together 2 s after the synced section (from 0 if nothing synced),
/// one after another in name order. Returns (track, clip, offset). The app
/// and the export use the same layout.
pub fn unsynced_layout(tracks: &[Track]) -> Vec<(usize, usize, f64)> {
    // Where the unsynced section starts: after the clips the sync placed.
    // Clips placed by hand don't count, so dragging an unsynced clip into
    // place doesn't push the rest of the section along.
    let synced_end = tracks
        .iter()
        .flat_map(|t| &t.clips)
        .filter(|c| c.synced && !c.manual)
        .map(|c| c.offset + c.duration)
        .fold(f64::NEG_INFINITY, f64::max);
    let start = if synced_end.is_finite() { synced_end + 2.0 } else { 0.0 };
    let mut out = vec![];
    for (ti, t) in tracks.iter().enumerate() {
        let mut idx: Vec<usize> = (0..t.clips.len()).filter(|&i| !t.clips[i].synced).collect();
        idx.sort_by(|&a, &b| natural_cmp(&t.clips[a].name, &t.clips[b].name));
        // On a track with a clip placed by hand past that point, start after it
        let track_end = t
            .clips
            .iter()
            .filter(|c| c.synced && c.offset + c.duration > start)
            .map(|c| c.offset + c.duration + 0.5)
            .fold(start, f64::max);
        let mut cursor = track_end;
        for ci in idx {
            out.push((ti, ci, cursor));
            cursor += t.clips[ci].duration + 0.5;
        }
    }
    out
}

/// Unsynced clips stay on their own tracks, moved to the end (as the app
/// shows them).
pub fn place_unsynced(tracks: &[Track]) -> Vec<Track> {
    let mut out = tracks.to_vec();
    for (ti, ci, offset) in unsynced_layout(tracks) {
        out[ti].clips[ci].offset = offset;
    }
    out.retain(|t| !t.clips.is_empty());
    out
}

fn by_offset(t: &Track) -> Vec<&Clip> {
    let mut v: Vec<&Clip> = t.clips.iter().collect();
    v.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal)); // stable, like Python
    v
}

/// Camera clips whose scratch audio can go: those where synced recorder
/// (audio-only) clips cover at least half the clip. With no recorder, or
/// where the recorder wasn't running, camera audio is kept.
pub fn scratch_to_strip(tracks: &[Track]) -> HashSet<String> {
    let mut rec: Vec<(f64, f64)> = tracks
        .iter()
        .filter(|t| !t.is_video)
        .flat_map(|t| &t.clips)
        .filter(|c| c.synced)
        .map(|c| (c.offset, c.offset + c.duration))
        .collect();
    rec.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = vec![];
    for (s, e) in rec {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let mut out = HashSet::new();
    for c in tracks.iter().filter(|t| t.is_video).flat_map(|t| &t.clips).filter(|c| c.synced) {
        let (s, e) = (c.offset, c.offset + c.duration);
        let covered: f64 = merged.iter().map(|&(a, b)| (e.min(b) - s.max(a)).max(0.0)).sum();
        if c.duration > 0.0 && covered >= 0.5 * c.duration {
            out.insert(c.path.clone());
        }
    }
    out
}

// ── FCP7 XML (Resolve / Premiere) ───────────────────────────────────────────

/// `strip`: camera clips (by path) whose scratch audio is left out of the
/// sequence. Bins always keep full media.
/// `seq`: the timeline's frame rate (see `fps::timeline_rate`).
pub fn build_fcp7_xml(tracks: &[Track], project_name: &str, id: IdGen, strip: &HashSet<String>, seq: Rate) -> Option<String> {
    let all: Vec<&Clip> = tracks.iter().flat_map(|t| &t.clips).collect();
    if all.is_empty() {
        return None;
    }
    let total = all.iter().map(|c| c.offset + c.duration).fold(f64::NEG_INFINITY, f64::max);

    use std::collections::HashMap;
    let mut file_ids: HashMap<&str, String> = HashMap::new();
    let mut master_ids: HashMap<&str, String> = HashMap::new();
    for c in &all {
        if !file_ids.contains_key(c.path.as_str()) {
            file_ids.insert(&c.path, id());
            master_ids.insert(&c.path, id());
        }
    }
    let mut layout: Vec<(usize, usize)> = vec![]; // (track idx, channel idx)
    let keep_audio = |c: &Clip| !(c.is_video && strip.contains(&c.path));
    for (ti, t) in tracks.iter().enumerate() {
        if t.is_video && !t.clips.iter().any(|c| keep_audio(c)) {
            continue;
        }
        let n = t.clips.iter().map(|c| channels(c).len()).max().unwrap_or(1);
        for ch in 0..n {
            layout.push((ti, ch));
        }
    }
    let audio_idx = |ti: usize, ch: usize| -> usize {
        layout.iter().position(|&(t, c)| t == ti && c == ch).map(|p| p + 1).unwrap_or(ch + 1)
    };
    // Clip index of each clip within its sequence track (links refer to these)
    let mut v_ci: HashMap<&str, usize> = HashMap::new();
    for t in tracks.iter().filter(|t| t.is_video) {
        for (k, c) in by_offset(t).into_iter().enumerate() {
            v_ci.insert(&c.path, k + 1);
        }
    }
    let mut a_ci: HashMap<(&str, usize), usize> = HashMap::new();
    for &(ti, ch) in &layout {
        let mut k = 1;
        for c in by_offset(&tracks[ti]) {
            if ch < channels(c).len() && keep_audio(c) {
                a_ci.insert((c.path.as_str(), ch), k);
                k += 1;
            }
        }
    }
    let mut seq_v: HashMap<&str, String> = HashMap::new();
    let mut seq_a: HashMap<&str, Vec<String>> = HashMap::new();
    for c in &all {
        seq_v.insert(&c.path, id());
        seq_a.insert(&c.path, channels(c).iter().map(|_| id()).collect());
    }

    let mut root = El::new("xmeml").attr("version", "4");
    let project = root.sub("project");
    project.text("name", project_name);
    let children = project.sub("children");

    // Bins
    for t in tracks {
        let bin = children.sub("bin");
        bin.text("name", &t.display_name);
        let bc = bin.sub("children");
        let mut clips: Vec<&Clip> = t.clips.iter().collect();
        clips.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        for c in clips {
            let mid = master_ids[c.path.as_str()].clone();
            let fid = file_ids[c.path.as_str()].clone();
            let chs = channels(c);
            // Master clips are in the file's own frames
            let cr = clip_rate(c, seq);
            let master = bc.add(El::new("clip").attr("id", mid.clone()));
            master.text("name", &c.name);
            master.text("duration", cr.frames(c.duration).to_string());
            rate_el(master, cr);
            master.text("masterclipid", mid.clone());
            master.text("ismasterclip", "TRUE");
            let media = master.sub("media");
            let v_item = id();
            let a_items: Vec<String> = chs.iter().map(|_| id()).collect();
            if c.is_video {
                let video = media.sub("video");
                let vt = video.sub("track");
                let vi = vt.add(El::new("clipitem").attr("id", v_item.clone()));
                vi.text("masterclipid", mid.clone());
                vi.add(file_element(&fid, c, seq));
                for (j, a) in a_items.iter().enumerate() {
                    link(vi, "audio", j + 1, 1, 1, a);
                }
                vt.text("enabled", "TRUE");
                vt.text("locked", "FALSE");
            }
            let audio = media.sub("audio");
            for a_id in &a_items {
                let at = audio.sub("track");
                let ai = at.add(El::new("clipitem").attr("id", a_id.clone()));
                ai.text("masterclipid", mid.clone());
                ai.add(file_element(&fid, c, seq));
                if c.is_video {
                    link(ai, "video", 1, 1, 1, &v_item);
                }
                for (k, other) in a_items.iter().enumerate() {
                    link(ai, "audio", k + 1, 1, 1, other);
                }
                at.text("enabled", "TRUE");
                at.text("locked", "FALSE");
            }
        }
    }

    // Sequence
    let seq_rate = seq;
    let seq_id = id();
    let seq = children.add(El::new("sequence").attr("id", seq_id.clone()));
    seq.text("name", "Synced Sequence");
    seq.text("duration", seq_rate.frames(total).to_string());
    rate_el(seq, seq_rate);
    let marker = seq.sub("marker");
    marker.text("name", "shotsynq 000");
    marker.text("in", "0");
    marker.text("out", "-1");
    let smedia = seq.sub("media");
    let mut svideo = El::new("video");
    let mut saudio = El::new("audio");

    let video_tracks: Vec<usize> = (0..tracks.len()).filter(|&i| tracks[i].is_video).collect();
    for (vti, &ti) in video_tracks.iter().enumerate() {
        let vtn = vti + 1;
        let t = &tracks[ti];
        let vt = svideo.sub("track");
        for (ci, c) in by_offset(t).into_iter().enumerate() {
            let ci = ci + 1;
            let p = c.path.as_str();
            // Timeline frames; the file's own rate is on its file element
            let dur = seq_rate.frames(c.duration);
            let start = seq_rate.frames(c.offset);
            let vi = vt.add(El::new("clipitem").attr("id", seq_v[p].clone()));
            vi.text("name", &c.name);
            vi.text("duration", dur.to_string());
            rate_el(vi, seq_rate);
            vi.text("in", "0");
            vi.text("out", dur.to_string());
            vi.text("start", start.to_string());
            vi.text("end", (start + dur).to_string());
            vi.text("masterclipid", master_ids[p].clone());
            vi.add(file_element(&file_ids[p], c, seq_rate));
            let st = vi.sub("sourcetrack");
            st.text("mediatype", "video");
            st.text("trackindex", "1");
            link(vi, "video", vtn, ci, vtn, &seq_v[p]);
            if keep_audio(c) {
                for (ch, a_id) in seq_a[p].iter().enumerate() {
                    link(vi, "audio", audio_idx(ti, ch), a_ci.get(&(p, ch)).copied().unwrap_or(ci), vtn, a_id);
                }
            }
        }
        vt.text("enabled", "TRUE");
        vt.text("locked", "FALSE");
    }
    // Frame size from a camera shooting at the timeline's rate
    let first_video = all
        .iter()
        .find(|c| c.is_video && clip_rate(c, seq_rate) == seq_rate)
        .or_else(|| all.iter().find(|c| c.is_video));
    let fmt = svideo.sub("format");
    let sc = fmt.sub("samplecharacteristics");
    sc.text("width", first_video.map(|c| c.width).unwrap_or(1920).to_string());
    sc.text("height", first_video.map(|c| c.height).unwrap_or(1080).to_string());
    sc.text("anamorphic", "FALSE");
    sc.text("pixelaspectratio", "square");
    rate_el(sc, seq_rate);

    for &(ti, ch) in &layout {
        let t = &tracks[ti];
        let at = saudio.sub("track");
        let vtn = video_tracks.iter().position(|&v| v == ti).map(|p| p + 1).unwrap_or(1);
        for c in by_offset(t) {
            if ch >= channels(c).len() || !keep_audio(c) {
                continue;
            }
            let p = c.path.as_str();
            let ci = a_ci[&(p, ch)];
            let dur = seq_rate.frames(c.duration);
            let start = seq_rate.frames(c.offset);
            let ai = at.add(El::new("clipitem").attr("id", seq_a[p][ch].clone()));
            ai.text("name", &c.name);
            ai.text("duration", dur.to_string());
            rate_el(ai, seq_rate);
            ai.text("in", "0");
            ai.text("out", dur.to_string());
            ai.text("start", start.to_string());
            ai.text("end", (start + dur).to_string());
            ai.text("masterclipid", master_ids[p].clone());
            ai.add(file_element(&file_ids[p], c, seq_rate));
            let st = ai.sub("sourcetrack");
            st.text("mediatype", "audio");
            st.text("trackindex", (ch + 1).to_string());
            if c.is_video {
                link(ai, "video", vtn, v_ci.get(p).copied().unwrap_or(ci), vtn, &seq_v[p]);
            }
            for (k, other) in seq_a[p].iter().enumerate() {
                link(ai, "audio", audio_idx(ti, k), a_ci.get(&(p, k)).copied().unwrap_or(ci), vtn, other);
            }
        }
        at.text("enabled", "TRUE");
        at.text("locked", "FALSE");
    }
    smedia.add(svideo);
    smedia.add(saudio);
    seq.text("uuid", seq_id);

    let io = root.sub("importoptions");
    io.text("createnewproject", "FALSE");
    io.text("targetprojectname", project_name);
    io.text("defsequencepresetname", "useFirstClipSettings");
    io.text("displaynonfatalerrors", "TRUE");
    io.text("filterreconnectmediafiles", "TRUE");
    io.text("filterincludemarkers", "TRUE");
    io.text("filterincludeeffects", "TRUE");
    io.text("filterincludesequencesettings", "FALSE");

    Some(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE xmeml>\n{}", root.serialize()))
}

// ── FCPXML ───────────────────────────────────────────────────────────────────

pub fn build_fcpxml(tracks: &[Track], project_name: &str, id: IdGen, strip: &HashSet<String>, seq: Rate) -> Option<String> {
    let all: Vec<&Clip> = tracks.iter().flat_map(|t| &t.clips).collect();
    if all.is_empty() {
        return None;
    }
    let total = all.iter().map(|c| c.offset + c.duration).fold(f64::NEG_INFINITY, f64::max);
    // Times at a rate, in whole frames: "1001/30000s" style
    let at = |r: Rate, s: f64| -> String {
        let (num, den) = r.fraction();
        format!("{}/{}s", r.frames(s) * den, num)
    };
    let secs = |s: f64| at(seq, s);
    let mut root = El::new("fcpxml").attr("version", "1.10");
    let res = root.sub("resources");
    // One format per frame size and rate: the timeline's first (r0), then
    // each camera's own, so FCP conforms clips shot at other rates
    let mut formats: Vec<(u32, u32, Rate)> = vec![];
    let fv = all
        .iter()
        .find(|c| c.is_video && clip_rate(c, seq) == seq)
        .or_else(|| all.iter().find(|c| c.is_video));
    formats.push((fv.map(|c| c.width).unwrap_or(1920), fv.map(|c| c.height).unwrap_or(1080), seq));
    for c in all.iter().filter(|c| c.is_video) {
        let k = (c.width, c.height, clip_rate(c, seq));
        if !formats.contains(&k) {
            formats.push(k);
        }
    }
    for (i, &(w, h, r)) in formats.iter().enumerate() {
        let (num, den) = r.fraction();
        let mut f = El::new("format").attr("id", format!("r{i}"));
        if let Some(name) = fcpxml_format_name(w, h, r) {
            f = f.attr("name", name);
        }
        res.add(f.attr("frameDuration", format!("{den}/{num}s")).attr("width", w.to_string()).attr("height", h.to_string()));
    }
    let mut asset_ids: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    for c in &all {
        if !asset_ids.contains_key(c.path.as_str()) {
            let aid = id();
            let mut el = El::new("asset").attr("id", aid.clone()).attr("name", c.name.clone()).attr("start", "0s");
            if c.is_video {
                let r = clip_rate(c, seq);
                let fi = formats.iter().position(|&k| k == (c.width, c.height, r)).unwrap_or(0);
                el = el.attr("duration", at(r, c.duration)).attr("hasVideo", "1").attr("format", format!("r{fi}"));
            } else {
                el = el.attr("duration", secs(c.duration)).attr("hasVideo", "0");
            }
            let asset = res.add(el.attr("hasAudio", "1"));
            asset.add(El::new("media-rep").attr("kind", "original-media").attr("src", make_url(&c.path)));
            asset_ids.insert(&c.path, aid);
        }
    }
    let lib = root.sub("library");
    let ev = lib.add(El::new("event").attr("name", project_name));
    let pr = ev.add(El::new("project").attr("name", project_name));
    let seq = pr.add(
        El::new("sequence")
            .attr("duration", secs(total))
            .attr("format", "r0")
            .attr("tcStart", "0s")
            .attr("tcFormat", "NDF"),
    );
    let spine = seq.sub("spine");
    let gap = spine.add(
        El::new("gap")
            .attr("name", "Synced Timeline")
            .attr("offset", "0s")
            .attr("duration", secs(total))
            .attr("start", "0s"),
    );
    let (mut vl, mut al) = (1i64, -1i64);
    for t in tracks {
        let lane = if t.is_video {
            vl += 1;
            vl - 1
        } else {
            al -= 1;
            al + 1
        };
        for c in by_offset(t) {
            let mut el = El::new("asset-clip")
                .attr("name", c.name.clone())
                .attr("ref", asset_ids[c.path.as_str()].clone())
                .attr("lane", lane.to_string())
                .attr("offset", secs(c.offset))
                .attr("duration", secs(c.duration))
                .attr("start", "0s");
            if c.is_video && strip.contains(&c.path) {
                el = el.attr("srcEnable", "video");
            }
            let ce = gap.add(el);
            ce.text("note", &t.display_name);
        }
    }
    Some(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{}", root.serialize()))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Resolve,
    Premiere,
    Fcpxml,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportOptions {
    /// Leave camera scratch audio out wherever a recorder covers the clip.
    pub strip_camera_audio: bool,
    /// Leave unsynced clips out instead of placing them at the end.
    pub drop_unsynced: bool,
    /// Timeline frame rate; None = the rate most of the footage was shot at.
    pub fps: Option<f64>,
}

/// Prepare a copy of the tracks for export according to the options.
pub fn prepare(tracks: &[Track], opts: ExportOptions) -> Vec<Track> {
    let mut t = tracks.to_vec();
    if opts.drop_unsynced {
        for tr in &mut t {
            tr.clips.retain(|c| c.synced);
        }
        t.retain(|tr| !tr.clips.is_empty());
        t
    } else {
        place_unsynced(&t)
    }
}

/// Export the tracks to `path`.
pub fn export(tracks: &[Track], fmt: Format, path: &str, opts: ExportOptions) -> Result<(), String> {
    let t = prepare(tracks, opts);
    let strip = if opts.strip_camera_audio { scratch_to_strip(&t) } else { HashSet::new() };
    let seq = opts.fps.filter(|&f| f > 1.0).map(Rate::of).unwrap_or_else(|| fps::timeline_rate(&t));
    let mut ids = random_id;
    let xml = match fmt {
        Format::Resolve | Format::Premiere => build_fcp7_xml(&t, "ShotSynq Project", &mut ids, &strip, seq),
        Format::Fcpxml => build_fcpxml(&t, "ShotSynq Project", &mut ids, &strip, seq),
    }
    .ok_or("Nothing to export")?;
    std::fs::write(path, xml).map_err(|e| format!("Could not write {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(name: &str, fps: Option<f64>, dur: f64, offset: f64, tc: &str) -> Clip {
        Clip {
            path: format!("/media/{name}"),
            name: name.into(),
            duration: dur,
            frame_rate: fps,
            timecode: tc.into(),
            is_video: fps.is_some(),
            width: 1920,
            height: 1080,
            num_audio_channels: 2,
            offset,
            synced: true,
            ..Default::default()
        }
    }

    fn mixed() -> Vec<Track> {
        let mut a = Track::new("A cam".into(), String::new(), true, String::new());
        a.clips = vec![clip("a.mov", Some(25.0), 10.0, 0.0, "10:00:00:00"), clip("a2.mov", Some(25.0), 10.0, 12.0, "10:00:12:00")];
        let mut b = Track::new("Slow mo".into(), String::new(), true, String::new());
        b.clips = vec![clip("b.mov", Some(50.0), 4.0, 2.0, "00:00:00:00")];
        let mut c = Track::new("Phone".into(), String::new(), true, String::new());
        c.clips = vec![clip("c.mov", Some(119.88), 3.0, 1.0, "00:59:59;28")];
        let mut r = Track::new("Recorder".into(), String::new(), false, String::new());
        r.clips = vec![clip("r.wav", None, 20.0, 0.0, "00:00:00:00")];
        vec![a, b, c, r]
    }

    fn ids() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("ID{n:04}")
        }
    }

    /// The <file> element for `name` (first one written).
    fn file_el<'a>(xml: &'a str, name: &str) -> &'a str {
        xml.match_indices("<file ")
            .map(|(i, _)| &xml[i..i + xml[i..].find("</file>").unwrap()])
            .find(|f| f.contains(&format!("<name>{name}</name>")))
            .unwrap()
    }

    #[test]
    fn fcp7_mixed_rates() {
        let t = mixed();
        let seq = fps::timeline_rate(&t);
        assert_eq!(seq, Rate::of(25.0));
        let xml = build_fcp7_xml(&t, "P", &mut ids(), &HashSet::new(), seq).unwrap();
        // Each file at its own rate and length in its own frames
        let b = file_el(&xml, "b.mov");
        assert!(b.contains("<timebase>50</timebase>\n") && b.contains("<duration>200</duration>"), "{b}");
        let c = file_el(&xml, "c.mov");
        assert!(c.contains("<timebase>120</timebase>\n") && c.contains("<ntsc>TRUE</ntsc>"), "{c}");
        assert!(c.contains("<duration>360</duration>") && c.contains("<displayformat>DF</displayformat>"), "{c}");
        let a = file_el(&xml, "a.mov");
        assert!(a.contains("<frame>900000</frame>") && a.contains("<displayformat>NDF</displayformat>"), "{a}");
        // Audio files take the timeline's rate
        assert!(file_el(&xml, "r.wav").contains("<timebase>25</timebase>"));
        // On the timeline: 25 fps frames
        let seq_part = &xml[xml.find("<sequence").unwrap()..];
        assert!(seq_part.contains("<timebase>25</timebase>"));
        let bi = &seq_part[seq_part.find("<name>b.mov</name>").unwrap()..];
        assert!(bi.contains("<duration>100</duration>") && bi.contains("<start>50</start>") && bi.contains("<end>150</end>"), "{bi}");
    }

    #[test]
    fn fcp7_ntsc_timeline() {
        let t = mixed();
        let xml = build_fcp7_xml(&t, "P", &mut ids(), &HashSet::new(), Rate::of(119.88)).unwrap();
        let seq_part = &xml[xml.find("<sequence").unwrap()..];
        // 4 s at 119.88 = 479.52 -> 480 frames; starts at 2 s = 240 frames
        let bi = &seq_part[seq_part.find("<name>b.mov</name>").unwrap()..];
        assert!(bi.contains("<duration>480</duration>") && bi.contains("<start>240</start>"), "{bi}");
        assert!(seq_part[..200].contains("<ntsc>TRUE</ntsc>"));
    }

    #[test]
    fn fcpxml_mixed_rates() {
        let t = mixed();
        let xml = build_fcpxml(&t, "P", &mut ids(), &HashSet::new(), fps::timeline_rate(&t)).unwrap();
        assert!(xml.contains(r#"<format id="r0" name="FFVideoFormat1080p25" frameDuration="1/25s""#), "{xml}");
        assert!(xml.contains(r#"<format id="r1" name="FFVideoFormat1080p50" frameDuration="1/50s""#), "{xml}");
        // 119.88 has no stock name: size and frame duration only
        assert!(xml.contains(r#"<format id="r2" frameDuration="1001/120000s""#), "{xml}");
        // Assets in their own frames, pointing at their own format
        assert!(xml.contains(r#"name="b.mov" start="0s" duration="200/50s" hasVideo="1" format="r1""#), "{xml}");
        assert!(xml.contains(r#"name="c.mov" start="0s" duration="360360/120000s" hasVideo="1" format="r2""#), "{xml}");
        // Timeline positions in timeline frames
        assert!(xml.contains(r#"name="b.mov" ref="ID0003" lane="2" offset="50/25s" duration="100/25s""#), "{xml}");
    }

    #[test]
    fn export_uses_chosen_rate() {
        let dir = std::env::temp_dir().join(format!("shotsynq-fps-{}", std::process::id()));
        let path = dir.with_extension("xml");
        let opts = ExportOptions { fps: Some(50.0), ..Default::default() };
        export(&mixed(), Format::Resolve, path.to_str().unwrap(), opts).unwrap();
        let xml = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let seq_part = &xml[xml.find("<sequence").unwrap()..];
        assert!(seq_part[..300].contains("<timebase>50</timebase>"), "{}", &seq_part[..300]);
    }

    #[cfg(unix)]
    #[test]
    fn posix_url_has_single_slash_after_host() {
        assert_eq!(make_url("/home/me/Card A/clip 1.mov"), "file://localhost/home/me/Card%20A/clip%201.mov");
    }

    #[cfg(windows)]
    #[test]
    fn windows_url_keeps_drive_letter() {
        assert_eq!(make_url(r"C:\Shoot\clip 1.mov"), "file://localhost/C:/Shoot/clip%201.mov");
    }
}
