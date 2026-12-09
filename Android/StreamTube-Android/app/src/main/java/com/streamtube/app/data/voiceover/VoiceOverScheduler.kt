package com.streamtube.app.data.voiceover

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

/** The speech side of the scheduler, so tests can drive it without a real TTS. */
interface SpeechEngine {
    /** Speaks [text] at [rate]; resolves when the utterance finishes or is stopped. */
    suspend fun speak(text: String, rate: Float): Boolean

    /** Stops the current utterance, if any. */
    fun stop()
}

/**
 * Speaks caption cues at the original speaker's timestamps while the video
 * plays. The loop polls the playback position, and whenever the covered cue
 * window changes it stops the previous utterance and speaks the new cue, with
 * the video ducked to [duckVolume] for the duration. Pauses and seeks need no
 * special handling: they fall out of the position check.
 */
class VoiceOverScheduler(
    private val engine: SpeechEngine,
    private val rate: Float,
    private val duckVolume: Float,
) {
    /**
     * Index of the cue whose window covers [positionMs]: the last cue that
     * started at or before it. -1 when the position precedes every cue.
     */
    fun cueIndexAt(cues: List<VoiceOverCue>, positionMs: Long): Int {
        var lo = 0
        var hi = cues.lastIndex
        var found = -1
        while (lo <= hi) {
            val mid = (lo + hi) / 2
            if (cues[mid].startMs <= positionMs) {
                found = mid
                lo = mid + 1
            } else {
                hi = mid - 1
            }
        }
        return found
    }

    /**
     * Runs until the calling scope is cancelled. [position] returns the
     * current playback position in ms, [playing] whether the video is actually
     * playing, [duck] sets the video's volume (0..1).
     */
    suspend fun run(
        cues: List<VoiceOverCue>,
        position: () -> Long,
        playing: () -> Boolean,
        duck: (Float) -> Unit,
    ): Unit = coroutineScope {
        var activeIdx = -1
        var speakJob: Job? = null
        try {
            while (coroutineContext.isActive) {
                if (!playing()) {
                    if (speakJob != null || activeIdx != -1) {
                        speakJob?.cancel()
                        engine.stop()
                        duck(1f)
                        activeIdx = -1
                        speakJob = null
                    }
                    delay(POLL_MS)
                    continue
                }
                val pos = position()
                val idx = cueIndexAt(cues, pos)
                if (idx != activeIdx) {
                    speakJob?.cancel()
                    engine.stop()
                    duck(1f)
                    activeIdx = idx
                    val cue = cues.getOrNull(idx)
                    // Joining a window long after its phrase ended (a seek into
                    // the middle of a pause) stays silent: a translation far
                    // behind the picture confuses more than it helps.
                    if (cue != null && pos <= cue.endMs + END_SLOP_MS) {
                        duck(duckVolume)
                        speakJob = launch {
                            val ok = engine.speak(cue.text, rate)
                            duck(1f)
                            if (!ok) delay(SPEAK_RETRY_BACKOFF_MS)
                        }
                    }
                }
                delay(POLL_MS)
            }
        } finally {
            speakJob?.cancel()
            engine.stop()
            duck(1f)
        }
    }

    private companion object {
        const val POLL_MS = 100L
        /** A cue started this long ago is still worth speaking after a seek. */
        const val END_SLOP_MS = 1500L
        const val SPEAK_RETRY_BACKOFF_MS = 300L
    }
}
