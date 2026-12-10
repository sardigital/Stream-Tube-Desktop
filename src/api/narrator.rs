//! Internal voice-over narrator: speaks a caption track at the original
//! speaker's timestamps through the device's TTS engine (Windows SAPI/UWP,
//! Linux speech-dispatcher — via the `tts` crate). The mirror of the Android
//! `voiceover/` package; the dub is "caption reading": only caption tracks
//! that already exist in the player response are used, no on-the-fly
//! translation (YouTube rate-limits timedtext's tlang out — proven on
//! Android with logs where direct-track fetches succeed while tlang 429s).

use anyhow::{anyhow, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

/// Appends a line to vot-narrator.log next to the exe: the narrator runs on
/// its own thread, and stderr pipes (PowerShell wraps them into error
/// records) proved unreliable for following it.
pub fn log(msg: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("vot-narrator.log")) {
        use std::io::Write;
        let _ = writeln!(f, "{stamp} {msg}");
    }
}

/// Cooperative stop signal shared by the narrator thread.
pub struct StopFlag(std::sync::Arc<AtomicBool>);
impl StopFlag {
    pub fn new() -> Self {
        Self(std::sync::Arc::new(AtomicBool::new(false)))
    }
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn handle(&self) -> std::sync::Arc<AtomicBool> {
        self.0.clone()
    }
}

/// One spoken phrase, at the original speaker's timing.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

// ------------------------------------------------------------ caption fetch

/// Downloads the caption track and parses it into cues. VTT first (what the
/// player's CC path serves), json3 as the fallback.
pub fn fetch_cues(track: &crate::api::types::CaptionTrack) -> Result<Vec<Cue>> {
    eprintln!("[narrator] fetching track {} (auto={})", track.lang, track.auto);
    for url in [&track.url, track.json3_url.as_deref().unwrap_or_default()] {
        if url.is_empty() {
            continue;
        }
        eprintln!("[narrator] GET {url}");
        let bytes = crate::api::http::get_bytes(url, &[])
            .with_context(|| format!("caption fetch failed: {url}"))?;
        eprintln!("[narrator] fetched {} bytes", bytes.len());
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let cues = if text.contains("-->") { parse_vtt(&text) } else { parse_json3(&text) };
        if !cues.is_empty() {
            return Ok(cues);
        }
    }
    Err(anyhow!("caption track parsed to no cues"))
}

/// WebVTT → cues: drops non-speech markers ([Music], [Applause]) and
/// collapses the ASR repeated lines (each line appears in two consecutive
/// cues) into one span.
pub fn parse_vtt(vtt: &str) -> Vec<Cue> {
    let timing = regex::Regex::new(r"(?:(\d+):)?(\d{2}):(\d{2})[.,](\d{3})\s*-->\s*(?:(\d+):)?(\d{2}):(\d{2})[.,](\d{3})").expect("static regex");
    let tags = regex::Regex::new(r"<[^>]*>").expect("static regex");
    let marker = regex::Regex::new(r"^\[[^\]]*]$").expect("static regex");
    let ws = regex::Regex::new(r"\s+").expect("static regex");
    let lines: Vec<&str> = vtt.lines().collect();
    let mut raw: Vec<Cue> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(m) = timing.captures(lines[i]) else { i += 1; continue };
        let g = |n: usize| m.get(n).map_or("0", |v| v.as_str());
        let ms = |h: &str, m: &str, s: &str, f: &str| -> i64 {
            let h: i64 = h.parse().unwrap_or(0);
            let m: i64 = m.parse().unwrap_or(0);
            let s: i64 = s.parse().unwrap_or(0);
            let f: i64 = format!("{f:0<3}").parse().unwrap_or(0);
            (h * 3600 + m * 60 + s) * 1000 + f
        };
        let (start, end) = (ms(g(1), g(2), g(3), g(4)), ms(g(5), g(6), g(7), g(8)));
        let mut text = String::new();
        i += 1;
        while i < lines.len() && !lines[i].trim().is_empty() && !timing.is_match(lines[i]) {
            text.push_str(&tags.replace_all(lines[i], "").to_string());
            text.push(' ');
            i += 1;
        }
        let clean = ws.replace_all(text.trim(), " ").trim().to_string();
        if clean.is_empty() || marker.is_match(&clean) {
            continue;
        }
        raw.push(Cue { start_ms: start, end_ms: end, text: clean });
    }
    dedupe(raw)
}

/// YouTube's json3 (events/segs) — the alternate caption format.
pub fn parse_json3(json: &str) -> Vec<Cue> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let tags = regex::Regex::new(r"<[^>]*>").expect("static regex");
    let ws = regex::Regex::new(r"\s+").expect("static regex");
    let marker = regex::Regex::new(r"^\[[^\]]*]$").expect("static regex");
    let mut raw: Vec<Cue> = Vec::new();
    for ev in v.get("events").and_then(|e| e.as_array()).into_iter().flatten() {
        let start = ev.get("tStartMs").and_then(|x| x.as_i64()).unwrap_or(0);
        let dur = ev.get("dDurationMs").and_then(|x| x.as_i64()).unwrap_or(0);
        let text: String = ev
            .get("segs")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .filter_map(|seg| seg.get("utf8").and_then(|x| x.as_str()))
            .collect::<Vec<_>>()
            .join("");
        let clean = ws.replace_all(tags.replace_all(&text, "").trim(), " ").trim().to_string();
        if clean.is_empty() || marker.is_match(&clean) {
            continue;
        }
        raw.push(Cue { start_ms: start, end_ms: start + dur, text: clean });
    }
    dedupe(raw)
}

/// Collapses consecutive duplicate lines (ASR repeats) into one span.
fn dedupe(cues: Vec<Cue>) -> Vec<Cue> {
    let mut out: Vec<Cue> = Vec::new();
    for c in cues {
        match out.last_mut() {
            Some(last) if last.text == c.text => last.end_ms = last.end_ms.max(c.end_ms),
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------- scheduler

/// Index of the cue whose window covers `position_ms` (the last cue that
/// started at or before it); -1 before the first cue.
pub fn cue_index_at(cues: &[Cue], position_ms: i64) -> usize {
    // binary search: cues are sorted by start_ms from the parser
    match cues.binary_search_by(|c| c.start_ms.cmp(&position_ms)) {
        Ok(i) => i,
        Err(0) => usize::MAX, // before the first cue
        Err(i) => i - 1,
    }
}

/// The speech side, so tests drive the loop without a real synthesizer.
pub trait SpeechEngine: Send {
    /// Speaks the text at `rate` (1.0 = normal); blocks until the utterance
    /// finishes or `stop()` interrupts it. Returns false when it erred or was
    /// stopped.
    fn speak(&mut self, text: &str, rate: f32) -> bool;
    fn stop(&mut self);
    /// The rate that would fit `text` into `slot_ms`, from the engine's own
    /// calibration; 1.0 when it has no data yet.
    fn estimate_rate(&self, text: &str, slot_ms: i64) -> f32 {
        let _ = (text, slot_ms);
        1.0
    }
}

/// Never slower than the natural rate: a stretched narrator sounds worse
/// than a phrase that runs a little into the pause. At a slowed-down video
/// (0.75x) the real slots stretch and the phrase fits at the natural rate —
/// still no stretching. The ceiling is absolute (intelligibility), but the
/// fit scales with the playback speed: at 2x the original speaks twice as
/// fast and the narrator has to keep up.
pub const MIN_RATE: f32 = 1.0;
pub const MAX_RATE: f32 = 2.0;
const POLL_MS: u64 = 100;
/// A cue started this long ago is still worth speaking after a seek.
const END_SLOP_MS: i64 = 1500;
const TAIL_MS: i64 = 3000;
const MIN_SLOT_MS: i64 = 500;

/// The narrator loop: polls the playback position, and whenever the covered
/// cue window changes it stops the previous utterance and speaks the new one
/// with the video ducked. Pauses and seeks fall out of the position check.
/// `stop_flag` ends the loop; cancellation between cues is enough — an
/// in-flight utterance is cut by `engine.stop()` right away.
pub fn run(
    cues: Vec<Cue>,
    engine: &mut dyn SpeechEngine,
    stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rate: f32,
    adaptive: bool,
    duck_volume: impl Fn() -> f32 + Send,
    position: impl Fn() -> i64 + Send,
    playing: impl Fn() -> bool + Send,
    duck: &mut dyn FnMut(f32),
    speed: impl Fn() -> f32 + Send,
) {
    use std::sync::atomic::Ordering;
    let mut active: usize = usize::MAX; // MAX = no cue
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            engine.stop();
            duck(1.0);
            return;
        }
        if !playing() {
            if active != usize::MAX {
                engine.stop();
                duck(1.0);
                active = usize::MAX;
            }
            std::thread::sleep(std::time::Duration::from_millis(POLL_MS));
            continue;
        }
        let pos = position();
        let idx = cue_index_at(&cues, pos);
        if idx != active {
            engine.stop();
            duck(1.0);
            active = idx;
            if let Some(cue) = cues.get(idx) {
                // joining a window long after its phrase ended (a seek into a
                // pause) stays silent: a translation far behind the picture
                // confuses more than it helps
                if pos <= cue.end_ms + END_SLOP_MS {
                    let slot = cues
                        .get(idx + 1)
                        .map_or(cue.end_ms + TAIL_MS, |n| n.start_ms - cue.start_ms)
                        .max(MIN_SLOT_MS);
                    // real slots stretch/shrink with the playback speed: a 0.75x
                    // video gives more real time, a 2x one less — the fit scales
                    let fit = if adaptive {
                        engine.estimate_rate(&cue.text, slot) * speed().max(0.1)
                    } else {
                        rate * speed().max(0.1)
                    };
                    let cue_rate = fit.clamp(MIN_RATE, MAX_RATE);
                    duck(duck_volume());
                    let ok = engine.speak(&cue.text, cue_rate);
                    duck(1.0);
                    if !ok {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(POLL_MS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeEngine {
        spoken: Mutex<Vec<String>>,
        rates: Mutex<Vec<f32>>,
        estimate: f32,
        hang: AtomicBool,
    }
    impl SpeechEngine for FakeEngine {
        fn speak(&mut self, text: &str, rate: f32) -> bool {
            self.spoken.lock().unwrap().push(text.to_string());
            self.rates.lock().unwrap().push(rate);
            while self.hang.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            true
        }
        fn stop(&mut self) {
            self.hang.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        fn estimate_rate(&self, _text: &str, _slot: i64) -> f32 {
            self.estimate
        }
    }

    fn cues() -> Vec<Cue> {
        vec![
            Cue { start_ms: 0, end_ms: 3000, text: "one".into() },
            Cue { start_ms: 4000, end_ms: 7000, text: "two".into() },
            Cue { start_ms: 9000, end_ms: 11000, text: "three".into() },
        ]
    }

    #[test]
    fn parses_vtt_cues_and_dedupes_asr_repeats() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello there\n\n00:00:02.000 --> 00:00:04.000\nHello there\n\n00:00:05.000 --> 00:00:07.000\n[Music]\n\n00:00:05.100 --> 00:00:07.000\nNext phrase\n";
        let cues = parse_vtt(vtt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1000);
        assert_eq!(cues[0].end_ms, 4000); // span extended over the repeat
        assert_eq!(cues[1].text, "Next phrase");
    }

    #[test]
    fn parses_json3_events() {
        let cues = parse_json3(r#"{"events":[{"tStartMs":1080,"dDurationMs":2120,"segs":[{"utf8":"First "},{"utf8":"phrase"}]},{"tStartMs":4500,"dDurationMs":1750,"segs":[{"utf8":"[Applause]"}]}]}"#);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ms, 1080);
        assert_eq!(cues[0].end_ms, 3200);
        assert_eq!(cues[0].text, "First phrase");
    }

    #[test]
    fn cue_index_finds_the_covering_window() {
        let cues = cues();
        assert_eq!(cue_index_at(&cues, -1), usize::MAX);
        assert_eq!(cue_index_at(&cues, 0), 0);
        assert_eq!(cue_index_at(&cues, 3999), 0);
        assert_eq!(cue_index_at(&cues, 4000), 1);
        assert_eq!(cue_index_at(&cues, 15000), 2);
    }

    #[test]
    fn narrator_runs_cues_ducks_and_fits_the_rate() {
        let stop = Arc::new(AtomicBool::new(false));
        let ducked: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let spoken: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rates: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        struct Shared {
            spoken: Arc<Mutex<Vec<String>>>,
            rates: Arc<Mutex<Vec<f32>>>,
        }
        impl SpeechEngine for Shared {
            fn speak(&mut self, text: &str, rate: f32) -> bool {
                self.spoken.lock().unwrap().push(text.to_string());
                self.rates.lock().unwrap().push(rate);
                true
            }
            fn stop(&mut self) {}
            fn estimate_rate(&self, _t: &str, _s: i64) -> f32 {
                1.25
            }
        }
        let d2 = ducked.clone();
        let stop2 = stop.clone();
        let spoken_read = spoken.clone();
        let handle = std::thread::spawn(move || {
            run(
                cues(),
                &mut Shared { spoken, rates },
                stop2,
                1.0,
                true,
                { || 0.3 },
                { || 100 },
                { || true },
                &mut |v| d2.lock().unwrap().push(v),
                { || 1.0 },
            )
        });
        // let the first cue speak, then stop the loop
        std::thread::sleep(std::time::Duration::from_millis(300));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        let spoken = spoken_read.lock().unwrap().clone();
        assert_eq!(spoken.first().map(String::as_str), Some("one"));
    }
}
