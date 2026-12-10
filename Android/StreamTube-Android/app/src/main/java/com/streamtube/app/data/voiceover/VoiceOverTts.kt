package com.streamtube.app.data.voiceover

import android.content.Context
import android.media.AudioAttributes
import android.speech.tts.TextToSpeech
import android.speech.tts.Voice
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.withTimeoutOrNull
import java.util.Locale
import java.util.UUID

/**
 * The device's own speech synthesis for the voice-over track: a system
 * TextToSpeech with an installed offline voice for the target language.
 * Loads lazily ([prepare]) so a device without a usable voice fails fast and
 * visibly, before any network work matters. The video player keeps owning the
 * audio session — this engine only answers with cue audio, ducked under it by
 * the scheduler.
 */
class VoiceOverTts(private val context: Context) : com.streamtube.app.data.voiceover.SpeechEngine {
    private var tts: TextToSpeech? = null
    private var voiceLocale: Locale? = null

    /**
     * Synthesis speed of this voice at rate 1.0, chars per second, an EMA
     * over measured utterances (initial guess: a typical Russian TTS voice).
     * Feeds [estimateRate] — the adaptive speech rate.
     */
    var charsPerSecond: Double = 14.0
        internal set

    /** The locale actually synthesized (from the selected voice), for tests and UI. */
    val locale: Locale? get() = voiceLocale

    /** Set true when [prepare] failed because no installed voice matches. */
    var noVoice: Boolean = false
        private set

    private val attributes = AudioAttributes.Builder()
        .setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
        .build()

    private companion object {
        /** EMA weight for the chars-per-second calibration. */
        private const val CPS_EMA = 0.3
        private const val MIN_RATE = 0.75f
        private const val MAX_RATE = 1.5f
    }

    /**
     * Picks an installed offline voice for [language] (a tag like "ru" or
     * "ru-RU"). Voices marked as network-only or not-installed are skipped —
     * speaking through them silently degrades or stalls. Ties are resolved by
     * exact locale match, then quality, then name, so results are stable
     * across devices.
     */
    fun localVoice(voices: Set<Voice>, default: Voice?, language: String): Voice? {
        val tag = language.trim().replace('_', '-')
        val wanted = Locale.forLanguageTag(tag)
        val installed = voices.filter { !it.isNetworkConnectionRequired && TextToSpeech.Engine.KEY_FEATURE_NOT_INSTALLED !in it.features.orEmpty() }
        val matches = if (wanted.language.isBlank() || wanted.language == "und") installed
        else installed.filter { it.locale.language == wanted.language }
        return matches.firstOrNull { it == default && (wanted.country.isBlank() || it.locale.country == wanted.country) }
            ?: matches.sortedWith(compareByDescending<Voice> { it.locale == wanted }.thenByDescending { it.quality }.thenBy { it.name }).firstOrNull()
    }

    /**
     * Initializes the engine and installs a voice for [language]. Returns
     * false (and sets [noVoice]) when the device TTS is absent or has no
     * usable voice for the language — the caller surfaces that as an error
     * state, the feature does not fall back silently.
     */
    suspend fun prepare(language: String): Boolean {
        val wanted = Locale.forLanguageTag(language.trim().replace('_', '-'))
        tts?.let {
            // A live engine may carry the previous session's voice: switching
            // the spoken language must switch the voice, not reuse the old one
            // (a ru voice reading Dutch captions is exactly what it prevents).
            if (voiceLocale?.language == wanted.language) return true
            val voice = localVoice(it.voices.orEmpty(), it.defaultVoice, language)
            if (voice == null) {
                noVoice = true
                return false
            }
            return if (it.setVoice(voice) == TextToSpeech.SUCCESS) {
                voiceLocale = voice.locale
                true
            } else {
                noVoice = true
                false
            }
        }
        noVoice = false
        val ready = CompletableDeferred<Int>()
        val engine = TextToSpeech(context) { ready.complete(it) }
        try {
            // first-ever bind on old/low-end devices can take well over 10 s
        val status = withTimeoutOrNull(20_000) { ready.await() }
            if (status != TextToSpeech.SUCCESS) return false
            val voice = localVoice(engine.voices.orEmpty(), engine.defaultVoice, language)
            if (voice == null) {
                noVoice = true
                return false
            }
            if (engine.setVoice(voice) != TextToSpeech.SUCCESS ||
                engine.setAudioAttributes(attributes) != TextToSpeech.SUCCESS
            ) {
                noVoice = true
                return false
            }
            voiceLocale = voice.locale
            tts = engine
            return true
        } finally {
            if (tts !== engine) engine.shutdown()
        }
    }

    /** Speaks one cue at [rate] (1.0 = normal). Suspending: resolves when the utterance finishes. */
    override suspend fun speak(text: String, rate: Float): Boolean {
        val engine = tts ?: return false
        engine.setSpeechRate(rate)
        val done = CompletableDeferred<Boolean>()
        val id = UUID.randomUUID().toString()
        engine.setOnUtteranceProgressListener(object : android.speech.tts.UtteranceProgressListener() {
            override fun onStart(utteranceId: String?) = Unit
            override fun onRangeStart(utteranceId: String?, start: Int, end: Int, frame: Int) = Unit
            override fun onDone(utteranceId: String?) { done.complete(true) }
            @Deprecated("Required by the Android TTS callback")
            override fun onError(utteranceId: String?) { done.complete(false) }
            override fun onError(utteranceId: String?, errorCode: Int) { done.complete(false) }
            override fun onStop(utteranceId: String?, interrupted: Boolean) { done.complete(false) }
        })
        val queued = engine.speak(text, TextToSpeech.QUEUE_FLUSH, null, id)
        if (queued != TextToSpeech.SUCCESS) {
            android.util.Log.w("VoiceOver", "tts refused the utterance (${text.length} chars)")
            return false
        }
        val startedAt = android.os.SystemClock.elapsedRealtime()
        val ok = done.await()
        val durMs = android.os.SystemClock.elapsedRealtime() - startedAt
        if (ok && durMs > 200) {
            // normalize to rate 1.0: chars/s = len / (seconds / rate)
            val cps = text.length / (durMs / 1000.0 / rate)
            charsPerSecond = charsPerSecond * (1 - CPS_EMA) + cps * CPS_EMA
        }
        android.util.Log.d("VoiceOver", "tts spoke ${text.length} chars -> ok=$ok")
        return ok
    }

    override fun estimateRate(text: String, slotMs: Long): Float {
        if (charsPerSecond <= 0 || slotMs <= 0) return 1f
        val expectedMs = text.length / charsPerSecond * 1000
        return (expectedMs / slotMs).toFloat().coerceIn(MIN_RATE, MAX_RATE)
    }

    /** Stops the current utterance without shutting the engine down. */
    override fun stop() {
        tts?.stop()
    }

    fun release() {
        tts?.shutdown()
        tts = null
        voiceLocale = null
    }
}
