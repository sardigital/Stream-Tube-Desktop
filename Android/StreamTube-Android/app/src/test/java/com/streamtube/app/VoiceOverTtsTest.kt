package com.streamtube.app

import android.speech.tts.TextToSpeech
import android.speech.tts.Voice
import com.streamtube.app.data.voiceover.VoiceOverTts
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

/**
 * Voice selection: only installed offline voices speak, and the language of
 * the target must match — a network-only or not-installed voice would stall
 * or silently degrade the voice-over.
 */
@RunWith(RobolectricTestRunner::class)
class VoiceOverTtsTest {
    private val tts = VoiceOverTts(androidx.test.core.app.ApplicationProvider.getApplicationContext())

    private fun voice(name: String, locale: Locale, network: Boolean = false, installed: Boolean = true) =
        Voice(
            name, locale, Voice.QUALITY_NORMAL, Voice.LATENCY_NORMAL, network,
            if (installed) emptySet() else setOf(TextToSpeech.Engine.KEY_FEATURE_NOT_INSTALLED),
        )

    @Test
    fun noFallbackToNetworkVoiceOrDifferentLanguage() {
        val ru = Locale.forLanguageTag("ru-RU")
        val cloud = voice("cloud", ru, network = true)
        val missing = voice("missing", ru, installed = false)
        val spanish = voice("es", Locale.forLanguageTag("es"))
        assertNull(tts.localVoice(setOf(cloud, missing, spanish), cloud, "ru-RU"))
        val offline = voice("offline", ru)
        assertEquals(offline, tts.localVoice(setOf(cloud, missing, spanish, offline), cloud, "ru-RU"))
    }

    @Test
    fun exactLocaleMatchBeatsQuality() {
        val exact = voice("ru-ru", Locale.forLanguageTag("ru-RU"), network = false)
        val otherCountry = voice(
            "ru-de", Locale.forLanguageTag("ru-DE"), network = false,
        ).let { Voice(it.name, it.locale, Voice.QUALITY_VERY_HIGH, it.latency, false, emptySet<String>()) }
        assertEquals(exact, tts.localVoice(setOf(otherCountry, exact), null, "ru-RU"))
    }

    @Test
    fun higherQualityWinsWithinTheLanguage() {
        val plain = voice("plain", Locale.forLanguageTag("ru"), network = false)
        val hi = voice("hi", Locale.forLanguageTag("ru"), network = false)
            .let { Voice(it.name, it.locale, Voice.QUALITY_VERY_HIGH, it.latency, false, emptySet<String>()) }
        assertEquals(hi, tts.localVoice(setOf(plain, hi), null, "ru"))
    }

    @Test
    fun undeclaredLanguageUsesTheInstalledDefault() {
        val default = voice("default", Locale.US)
        val other = voice("other", Locale.UK)
        assertEquals(default, tts.localVoice(setOf(other, default), default, ""))
    }

    @Test
    fun estimateRateFitsThePhraseIntoTheSlot() {
        tts.charsPerSecond = 14.0 // 98 chars at this speed take 7 s at rate 1
        assertEquals(1.4f, tts.estimateRate("x".repeat(98), 5_000), 0.01f)
        // plenty of room: slow down instead of racing the speaker
        assertEquals(0.75f, tts.estimateRate("x".repeat(98), 20_000), 0.01f)
        // hopeless: clamp at the intelligibility ceiling
        assertEquals(1.5f, tts.estimateRate("x".repeat(300), 5_000), 0.01f)
    }

    @Test
    fun emptyOrUndLanguageMatchesEverythingInstalled() {
        val any = voice("any", Locale.forLanguageTag("de"))
        assertEquals(any, tts.localVoice(setOf(any), null, "und"))
        assertEquals(any, tts.localVoice(setOf(any), null, "  "))
    }
}
