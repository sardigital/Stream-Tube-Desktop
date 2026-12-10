//! Device speech synthesis for the internal voice-over: the `tts` crate
//! (Windows UWP SAPI, Linux speech-dispatcher). One engine per app, voice
//! switched per chosen caption language, adaptive rate calibrated from the
//! measured utterances — the mirror of the Android VoiceOverTts.

use anyhow::{anyhow, Result};

pub struct TtsEngine {
    inner: tts::Tts,
    /// set from another thread (video switch / dub stop): the wait loop in
    /// [`speak`] interrupts the synthesis as soon as it sees it
    interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// chars per second at rate 1.0, an EMA over measured utterances; feeds
    /// [`estimate_rate`] (initial guess: a typical system TTS voice)
    cps: f32,
    /// primary language of the currently installed voice ("", none yet)
    voice_lang: String,
}

impl TtsEngine {
    pub fn new() -> Result<Self> {
        // the platform backend: UWP on Windows, speech-dispatcher on Linux
        #[cfg(windows)]
        let backend = tts::Backends::WinRt;
        #[cfg(target_os = "linux")]
        let backend = tts::Backends::SpeechDispatcher;
        #[cfg(not(any(windows, target_os = "linux")))]
        compile_error!("internal voice-over: unsupported platform (Windows or Linux required)");
        crate::api::narrator::log(&format!("tts init (backend: {backend})"));
        let inner = tts::Tts::new(backend).map_err(|e| anyhow!("TTS engine init failed: {e}"))?;
        crate::api::narrator::log(&format!("tts init ok"));
        Ok(Self { inner, interrupt: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)), cps: 14.0, voice_lang: String::new() })
    }

    /// The engine is created on the narrator thread with the interrupt handle
    /// shared with the controller.
    pub fn with_interrupt(interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<Self> {
        let mut e = TtsEngine::new()?;
        e.interrupt = interrupt;
        Ok(e)
    }

    /// Arms the interrupt: the current utterance is cut short and `speak`
    /// returns false. Cleared automatically at the next speak.
    pub fn interrupt(&self) {
        self.interrupt.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The best installed voice for `language` (a tag like "ru" or "en-US"):
    /// exact tag match first, then the same primary language, then the
    /// engine's default; ties break by name for cross-launch stability.
    pub fn pick_voice(voices: &[tts::Voice], language: &str) -> Option<tts::Voice> {
        let want = language.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
        let matches: Vec<&tts::Voice> = voices
            .iter()
            .filter(|v| v.language().primary_language().to_ascii_lowercase() == want)
            .collect();
        if matches.is_empty() {
            return None;
        }
        matches
            .iter()
            .min_by_key(|v| v.language().to_string().to_ascii_lowercase())
            .map(|v| (*v).clone())
    }

    /// Installs a voice for `language`. Returns false when the device has no
    /// voice for it — the caller surfaces that (Android parity: no silent
    /// fallback to a wrong-language voice).
    pub fn set_language(&mut self, language: &str) -> Result<bool> {
        let base = language.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
        if self.voice_lang == base {
            return Ok(true);
        }
        let voices = self.inner.voices().map_err(|e| anyhow!("TTS voices failed: {e}"))?;
        crate::api::narrator::log(&format!("tts voices: {} installed, want {language}", voices.len()));
        let Some(voice) = Self::pick_voice(&voices, language) else {
            crate::api::narrator::log(&format!("tts: no voice for {language}"));
            return Ok(false);
        };
        crate::api::narrator::log(&format!("tts voice picked: {}", voice.name()));
        self.inner.set_voice(&voice).map_err(|e| anyhow!("TTS refused the voice: {e}"))?;
        self.voice_lang = base;
        Ok(true)
    }

    /// `multiplier` 1.0 = the device's normal speed; clamped 0.75-1.5 like the
    /// Android side. The `tts` crate rate is backend-specific: Windows passes
    /// it to WinRT SpeakingRate raw (1.0 = normal), speech-dispatcher wants
    /// -100..100 (0 = normal) — normalized from the reported min/max.
    pub fn set_rate_multiplier(&mut self, multiplier: f32) {
        let (min, max) = (self.inner.min_rate(), self.inner.max_rate());
        let value = if min >= 0.0 {
            // a non-negative scale with normal at ~1.0 (WinRT 0.5..6.0)
            multiplier * 1.0f32.max(min)
        } else {
            // -100..100 with 0 = normal (speech-dispatcher)
            (multiplier - 1.0) * 100.0
        };
        let value = value.clamp(min, max);
        self.inner.set_rate(value).ok();
    }

    /// Blocks until the utterance finishes (or `stop()` interrupts); measures
    /// the duration to recalibrate [`estimate_rate`].
    pub fn speak(&mut self, text: &str, rate: f32) -> bool {
        crate::api::narrator::log(&format!("speak ({} chars, rate={rate:.2})", text.len()));
        self.set_rate_multiplier(rate);
        self.interrupt.store(false, std::sync::atomic::Ordering::Relaxed);
        if self.inner.speak(text, true).is_err() {
            return false;
        }
        let started = std::time::Instant::now();
        // worst case: a very slow voice at a small rate — bound the wait
        let limit = std::time::Duration::from_secs((text.len() as f64 / 6.0).ceil().max(5.0) as u64);
        while self.inner.is_speaking().unwrap_or(true) {
            if self.interrupt.load(std::sync::atomic::Ordering::Relaxed) {
                self.stop();
                return false;
            }
            if started.elapsed() > limit {
                self.stop();
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let dur = started.elapsed().as_secs_f64();
        if dur > 0.2 {
            // normalize the observed speed back to rate 1.0
            let cps = text.len() as f32 / (dur / rate as f64) as f32;
            self.cps = self.cps * 0.7 + cps * 0.3;
        }
        true
    }

    pub fn stop(&mut self) {
        self.inner.stop().ok();
    }

    /// The rate that would fit `text` into `slot_ms` (Android mirror of
    /// VoiceOverTts::estimateRate).
    pub fn estimate_rate(&self, text: &str, slot_ms: i64) -> f32 {
        estimate_rate(self.cps, text, slot_ms)
    }
}

impl super::narrator::SpeechEngine for TtsEngine {
    fn speak(&mut self, text: &str, rate: f32) -> bool {
        TtsEngine::speak(self, text, rate)
    }

    fn stop(&mut self) {
        TtsEngine::stop(self);
    }

    fn estimate_rate(&self, text: &str, slot_ms: i64) -> f32 {
        TtsEngine::estimate_rate(self, text, slot_ms)
    }
}

/// Pure calibration math, shared with tests (no backend needed).
fn estimate_rate(cps: f32, text: &str, slot_ms: i64) -> f32 {
    if cps <= 0.0 || slot_ms <= 0 {
        return 1.0;
    }
    // the RAW ratio: the scheduler clamps against the playback speed
    text.len() as f32 / cps * 1000.0 / slot_ms as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_rate_fits_the_phrase_into_the_slot() {
        // 98 chars at 14 cps = 7 s at rate 1 → 1.4 in a 5 s slot
        assert!((estimate_rate(14.0, &"x".repeat(98), 5000) - 1.4).abs() < 0.01);
        // plenty of room: below 1.0, the scheduler floors it at the natural rate
        assert!((estimate_rate(14.0, &"x".repeat(98), 20000) - 0.35).abs() < 0.01);
        // hopeless: way above 1.0, the scheduler caps it
        assert!(estimate_rate(14.0, &"x".repeat(300), 5000) > 3.0);
    }

    #[test]
    fn estimate_rate_without_calibration_is_neutral() {
        assert_eq!(estimate_rate(0.0, "whatever", 1000), 1.0);
        assert_eq!(estimate_rate(14.0, "whatever", 0), 1.0);
    }
}
