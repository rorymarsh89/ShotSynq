//! Frame rates: reading them from files, picking the timeline's rate when
//! clips differ, and writing them the way each editor expects.

use crate::model::Track;

/// Rates cameras actually shoot, as exact fractions. NTSC rates are N*1000/1001.
const STANDARD: &[(i64, i64)] = &[
    (24000, 1001), (24, 1), (25, 1), (30000, 1001), (30, 1),
    (48000, 1001), (48, 1), (50, 1), (60000, 1001), (60, 1),
    (72, 1), (90, 1), (96, 1), (100, 1), (120000, 1001), (120, 1),
    (150, 1), (180, 1), (200, 1), (240000, 1001), (240, 1),
];

/// "30000/1001" -> 29.97003. None for "0/0" and other junk.
pub fn parse_ratio(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/').unwrap_or((s, "1"));
    let v = n.trim().parse::<f64>().ok()? / d.trim().parse::<f64>().ok()?;
    (v.is_finite() && v > 1.0 && v < 1000.0).then_some(v)
}

/// Snap a measured rate to the standard rate it means: a phone's variable
/// 29.87 average is 29.97, 119.8801 is 119.88. Rates no camera uses are just
/// rounded to 3 decimals.
pub fn snap(v: f64) -> f64 {
    let best = STANDARD
        .iter()
        .map(|&(n, d)| n as f64 / d as f64)
        .min_by(|a, b| (a - v).abs().total_cmp(&(b - v).abs()))
        .unwrap();
    let r = if (best - v).abs() / best < 0.006 { best } else { v };
    (r * 1000.0).round() / 1000.0
}

/// A rate as the editors write it: whole-number timebase plus the NTSC flag
/// (29.97 = 30 NTSC, 119.88 = 120 NTSC).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rate {
    pub timebase: i64,
    pub ntsc: bool,
}

impl Rate {
    pub fn of(fps: f64) -> Rate {
        let fps = snap(fps);
        let tb = fps.round() as i64;
        // NTSC: about 0.1% under the whole number
        let ntsc = (fps - tb as f64 * 1000.0 / 1001.0).abs() < 0.01 && (fps - tb as f64).abs() > 0.001;
        // An odd rate (12.5) gets the nearest whole number: all XML can say
        Rate { timebase: tb.max(1), ntsc }
    }

    /// Frames per second, exactly.
    pub fn fps(self) -> f64 {
        let (n, d) = self.fraction();
        n as f64 / d as f64
    }

    /// (num, den) frames per second: 30000/1001, 25/1.
    pub fn fraction(self) -> (i64, i64) {
        if self.ntsc { (self.timebase * 1000, 1001) } else { (self.timebase, 1) }
    }

    /// Whole frames in `seconds`.
    pub fn frames(self, seconds: f64) -> i64 {
        let (n, d) = self.fraction();
        (seconds * n as f64 / d as f64).round_ties_even() as i64
    }

    /// Label for people: "23.976", "25", "119.88".
    pub fn label(self) -> String {
        let v = (self.fps() * 1000.0).round() / 1000.0;
        crate::model::py_float(v).trim_end_matches(".0").to_string()
    }
}

/// Video frame rates in use, most used first (by running time), with how
/// many clips use each.
pub fn rates_in_use(tracks: &[Track]) -> Vec<(Rate, usize)> {
    let mut seen: Vec<(Rate, usize, f64)> = vec![];
    for c in tracks.iter().flat_map(|t| &t.clips).filter(|c| c.is_video) {
        let Some(f) = c.frame_rate.filter(|&f| f > 1.0) else { continue };
        let r = Rate::of(f);
        match seen.iter_mut().find(|s| s.0 == r) {
            Some(s) => {
                s.1 += 1;
                s.2 += c.duration;
            }
            None => seen.push((r, 1, c.duration)),
        }
    }
    // Stable: a tie keeps the rate seen first
    seen.sort_by(|a, b| b.2.total_cmp(&a.2));
    seen.into_iter().map(|(r, n, _)| (r, n)).collect()
}

/// The timeline's rate when nothing is chosen: the rate most of the footage
/// was shot at (slow-motion B-roll doesn't take over a 25 fps shoot), else 25.
pub fn timeline_rate(tracks: &[Track]) -> Rate {
    rates_in_use(tracks).first().map(|r| r.0).unwrap_or(Rate { timebase: 25, ntsc: false })
}

/// Frame count of a start timecode "HH:MM:SS:FF" (";" before the frames
/// means drop frame) at `rate`, and whether it is drop frame.
pub fn timecode_frames(tc: &str, rate: Rate) -> Option<(i64, bool)> {
    let drop = tc.contains(';') && rate.ntsc && rate.timebase % 30 == 0;
    let p: Vec<i64> = tc.split([':', ';', '.']).map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
    let [h, m, s, f] = p[..] else { return None };
    let tb = rate.timebase;
    let mut n = (h * 3600 + m * 60 + s) * tb + f;
    if drop {
        // 2 frame numbers skipped per minute at 29.97 (4 at 59.94), except every 10th
        let per = tb / 15;
        let mins = h * 60 + m;
        n -= per * (mins - mins / 10);
    }
    Some((n, drop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Clip;

    #[test]
    fn snaps_measured_rates() {
        assert_eq!(snap(30000.0 / 1001.0), 29.97);
        assert_eq!(snap(29.87), 29.97);
        assert_eq!(snap(119.8801), 119.88);
        assert_eq!(snap(24000.0 / 1001.0), 23.976);
        assert_eq!(snap(25.0), 25.0);
        assert_eq!(snap(12.5), 12.5);
    }

    #[test]
    fn ntsc_rates() {
        assert_eq!(Rate::of(119.88), Rate { timebase: 120, ntsc: true });
        assert_eq!(Rate::of(119.88).fraction(), (120000, 1001));
        assert_eq!(Rate::of(23.976).fraction(), (24000, 1001));
        assert_eq!(Rate::of(59.94), Rate { timebase: 60, ntsc: true });
        assert_eq!(Rate::of(50.0), Rate { timebase: 50, ntsc: false });
        assert_eq!(Rate::of(119.88).label(), "119.88");
        assert_eq!(Rate::of(25.0).label(), "25");
        // An hour at 29.97 is 107892 frames, not 108000
        assert_eq!(Rate::of(29.97).frames(3600.0), 107892);
    }

    #[test]
    fn parses_ratios() {
        assert_eq!(parse_ratio("25/1"), Some(25.0));
        assert_eq!(parse_ratio("0/0"), None);
        assert_eq!(parse_ratio("90000/1"), None);
    }

    fn track(rates: &[(f64, f64)]) -> Track {
        let mut t = Track::new("A".into(), String::new(), true, String::new());
        t.clips = rates
            .iter()
            .map(|&(fps, dur)| Clip { frame_rate: Some(fps), duration: dur, is_video: true, ..Default::default() })
            .collect();
        t
    }

    #[test]
    fn timeline_follows_most_footage() {
        // First clip is slow motion; most of the shoot is 25
        let tracks = vec![track(&[(100.0, 10.0)]), track(&[(25.0, 300.0), (25.0, 200.0)])];
        assert_eq!(timeline_rate(&tracks), Rate::of(25.0));
        let used = rates_in_use(&tracks);
        assert_eq!(used, vec![(Rate::of(25.0), 2), (Rate::of(100.0), 1)]);
        assert_eq!(timeline_rate(&[]), Rate::of(25.0));
    }

    #[test]
    fn drop_frame_timecode() {
        let r = Rate::of(29.97);
        assert_eq!(timecode_frames("00:01:00;02", r), Some((1800, true)));
        assert_eq!(timecode_frames("00:10:00;00", r), Some((17982, true)));
        assert_eq!(timecode_frames("01:00:00:00", Rate::of(25.0)), Some((90000, false)));
        assert_eq!(timecode_frames("01:00:00;00", r), Some((107892, true)));
    }
}
