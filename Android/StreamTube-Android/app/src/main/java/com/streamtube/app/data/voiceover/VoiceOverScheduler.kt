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

    /**
     * The speech rate that would fit [text] into a [slotMs] window, 1.0 when
     * the engine cannot predict (no calibration data yet). Engines calibrate
     * from their own measured synthesis speed.
     */
    fun estimateRate(text: String, slotMs: Long): Float = 1f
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
    /** The original-audio level while a cue speaks; a provider, so a settings
     *  change made mid-playback applies from the next cue. */
    private val duckVolume: () -> Float,
    /** Fit each phrase into its slot by raising/lowering the rate (0.75-1.5x). */
    private val adaptiveRate: Boolean = true,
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
        var lastBeat = 0L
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
                if (System.currentTimeMillis() - lastBeat > 3000) {
                    lastBeat = System.currentTimeMillis()
                    android.util.Log.d("VoiceOver", "sched: pos=$pos idx=$idx active=$activeIdx speaking=${speakJob?.isActive == true} stale=${idx >= 0 && pos > cues[idx].endMs + END_SLOP_MS}")
                }
                if (idx != activeIdx) {
                    if (speakJob?.isActive == true) {
                        android.util.Log.w("VoiceOver", "interrupting an in-flight utterance (idx $activeIdx -> $idx)")
                    }
                    speakJob?.cancel()
                    engine.stop()
                    duck(1f)
                    activeIdx = idx
                    val cue = cues.getOrNull(idx)
                    // Joining a window long after its phrase ended (a seek into
                    // the middle of a pause) stays silent: a translation far
                    // behind the picture confuses more than it helps.
                    if (cue != null && pos <= cue.endMs + END_SLOP_MS) {
                        android.util.Log.d("VoiceOver", "speaking cue $idx at pos=$pos (rate=${cueRate(cues, idx)}): ${cue.text.take(50)}")
                        duck(duckVolume())
                        speakJob = launch {
                            val ok = engine.speak(cue.text, cueRate(cues, idx))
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

    /**
     * The rate for cue [idx]: the manual setting times the engine's
     * slot-fitting estimate. The slot runs to the next cue's start (the
     * original speaker's pause is spare room for the translation); the last
     * cue gets its own span plus a tail.
     */
    private fun cueRate(cues: List<VoiceOverCue>, idx: Int): Float {
        val cue = cues[idx]
        val next = cues.getOrNull(idx + 1)
        val slot = (next?.startMs ?: cue.endMs + TAIL_MS) - cue.startMs
        val fit = if (adaptiveRate) engine.estimateRate(cue.text, slot.coerceAtLeast(MIN_SLOT_MS)) else 1f
        return (fit * rate).coerceIn(MIN_RATE, MAX_RATE)
    }

    private companion object {
        const val MIN_SLOT_MS = 500L
        const val TAIL_MS = 3000L
        const val MIN_RATE = 0.75f
        const val MAX_RATE = 1.5f
        const val POLL_MS = 100L
        /** A cue started this long ago is still worth speaking after a seek. */
        const val END_SLOP_MS = 1500L
        const val SPEAK_RETRY_BACKOFF_MS = 300L
    }
}
