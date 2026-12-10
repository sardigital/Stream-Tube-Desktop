package com.streamtube.app

import com.streamtube.app.data.voiceover.SpeechEngine
import com.streamtube.app.data.voiceover.VoiceOverCue
import com.streamtube.app.data.voiceover.VoiceOverScheduler
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

/**
 * The scheduler decides which phrase is spoken when. Driven by a fake engine
 * and a scripted clock: cue selection, ducking, seeks and pauses.
 */
@OptIn(ExperimentalCoroutinesApi::class)
@RunWith(RobolectricTestRunner::class)
class VoiceOverSchedulerTest {
    private class FakeEngine : SpeechEngine {
        val spoken = mutableListOf<String>()
        val rates = mutableListOf<Float>()
        var estimate: Float = 1f
        override fun estimateRate(text: String, slotMs: Long): Float = estimate
        @Volatile var hang = false
        @Volatile var speakMs = 0L
        var stops = 0
            private set
        val speaking: Boolean get() = pending.isNotEmpty()
        private val pending = mutableListOf<CompletableDeferred<Unit>>()

        override suspend fun speak(text: String, rate: Float): Boolean {
            spoken += text
            rates += rate
            val latch = CompletableDeferred<Unit>()
            pending += latch
            if (hang) {
                latch.await()
            } else if (speakMs > 0) {
                kotlinx.coroutines.delay(speakMs)
            }
            pending.remove(latch)
            return true
        }

        override fun stop() {
            stops++
            pending.forEach { it.complete(Unit) }
            pending.clear()
        }
    }

    private val cues = listOf(
        VoiceOverCue(0, 3_000, "one"),
        VoiceOverCue(4_000, 7_000, "two"),
        VoiceOverCue(9_000, 11_000, "three"),
    )

    // -- cueIndexAt ----------------------------------------------------------

    @Test
    fun cueIndexFindsTheCoveringWindow() {
        val s = VoiceOverScheduler(FakeEngine(), rate = 1f, duckVolume = { 0.3f })
        assertEquals(-1, s.cueIndexAt(cues, -1))
        assertEquals(0, s.cueIndexAt(cues, 0))
        assertEquals(0, s.cueIndexAt(cues, 3_999))
        assertEquals(1, s.cueIndexAt(cues, 4_000))
        assertEquals(2, s.cueIndexAt(cues, 15_000))
    }

    // -- the scheduler loop --------------------------------------------------

    @Test
    fun speaksCuesInSequenceAndDucksWhileSpeaking() = runTest {
        val engine = FakeEngine().apply { speakMs = 200 }
        val duck = mutableListOf<Float>()
        var pos = 500L
        val job = launch { VoiceOverScheduler(engine, 1f, { 0.3f }).run(cues, { pos }, { true }, duck::add) }
        advanceTimeBy(150)
        assertEquals("one", engine.spoken.first())
        assertTrue("ducked during speech", duck.contains(0.3f))
        pos = 4_500 // seek into the second window mid-utterance
        advanceTimeBy(600)
        assertEquals("two", engine.spoken.last())
        assertTrue("volume restored between cues", duck.contains(1f))
        job.cancel()
    }

    @Test
    fun pausesStopSpeechAndRestoreVolume() = runTest {
        val engine = FakeEngine().apply { hang = true }
        val duck = mutableListOf<Float>()
        var playing = true
        val job = launch { VoiceOverScheduler(engine, 1f, { 0.3f }).run(cues, { 500L }, { playing }, duck::add) }
        advanceTimeBy(200)
        assertTrue(engine.speaking)
        playing = false
        advanceTimeBy(300)
        assertTrue("utterance stopped", engine.stops >= 1)
        assertEquals("volume restored", 1f, duck.last(), 0.001f)
        job.cancel()
    }

    @Test
    fun lateJoinBeyondThePhraseStaysSilent() = runTest {
        val engine = FakeEngine()
        val duck = mutableListOf<Float>()
        val job = launch { VoiceOverScheduler(engine, 1f, { 0.3f }).run(cues, { 8_600L }, { true }, duck::add) }
        // 8600 sits in cue "two"'s window (4000..9000) but past its end (7000) + slop (1500)
        advanceTimeBy(500)
        assertEquals(0, engine.spoken.size)
        assertTrue("no ducking below full volume without speech", duck.none { it < 1f })
        job.cancel()
    }

    @Test
    fun adaptiveRateFitsThePhraseIntoTheSlot() = runTest {
        val engine = FakeEngine().apply { estimate = 1.25f; speakMs = 50 }
        val duck = mutableListOf<Float>()
        val job = launch {
            VoiceOverScheduler(engine, rate = 1f, duckVolume = { 0.3f }, adaptiveRate = true)
                .run(cues, { 100L }, { true }, duck::add)
        }
        advanceTimeBy(400)
        // slot of cue 0 = 4000 ms; estimate 1.25 * manual 1.0
        assertEquals(listOf(1.25f), engine.rates)
        job.cancel()
    }

    @Test
    fun fixedRateStaysConstantWhenAdaptiveIsOff() = runTest {
        val engine = FakeEngine().apply { estimate = 1.25f; speakMs = 50 }
        val duck = mutableListOf<Float>()
        val job = launch {
            VoiceOverScheduler(engine, rate = 1f, duckVolume = { 0.3f }, adaptiveRate = false)
                .run(cues, { 100L }, { true }, duck::add)
        }
        advanceTimeBy(400)
        assertEquals(listOf(1f), engine.rates)
        job.cancel()
    }

    @Test
    fun gapBetweenWindowsSpeaksNothingExtra() = runTest {
        val engine = FakeEngine().apply { speakMs = 50 }
        val duck = mutableListOf<Float>()
        var pos = 100L
        val job = launch { VoiceOverScheduler(engine, 1f, { 0.3f }).run(cues, { pos }, { true }, duck::add) }
        advanceTimeBy(1_000)
        assertEquals(listOf("one"), engine.spoken)
        pos = 8_600L // past "two"'s speakable span
        advanceTimeBy(400)
        assertEquals(listOf("one"), engine.spoken)
        job.cancel()
    }
}
