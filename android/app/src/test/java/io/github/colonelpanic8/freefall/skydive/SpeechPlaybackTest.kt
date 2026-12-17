@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.skydive

import android.media.MediaRecorder
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SpeechPlaybackTest {
    @Test
    fun `stopping playback invalidates callbacks including a scheduled echo tail`() =
        runTest {
            val states = mutableListOf<Boolean>()
            val playback = SpeechPlayback(this, {}, states::add)
            playback.start(10) { true }
            val first = playback.activeId
            playback.finished(first)
            playback.stop()
            playback.start(5) { true }
            val next = playback.activeId
            playback.finished(first)
            advanceTimeBy(300)
            assertEquals(next, playback.activeId)
            playback.finished(next)
            advanceUntilIdle()
            assertEquals(listOf(true, false, true, false), states)
            assertNull(playback.activeId)
        }

    @Test
    fun `a failed replacement releases the microphone and stale completions are ignored`() =
        runTest {
            val states = mutableListOf<Boolean>()
            val playback = SpeechPlayback(this, {}, states::add)
            playback.start(15) { true }
            val first = playback.activeId
            playback.start(5) { false }
            playback.finished(first)
            advanceUntilIdle()
            assertNull(playback.activeId)
            assertEquals(false, states.last())
            assertEquals(1, states.count { !it })
        }

    @Test
    fun `missing engine completion cannot keep the microphone gated indefinitely`() =
        runTest {
            var stops = 0
            val states = mutableListOf<Boolean>()
            val playback = SpeechPlayback(this, { stops++ }, states::add)
            playback.start(2000) { true }
            advanceTimeBy(120001)
            assertEquals(1, stops)
            assertNull(playback.activeId)
            assertEquals(listOf(true, false), states)
        }

    @Test
    fun `listening audio always uses voice recognition source`() {
        assertEquals(MediaRecorder.AudioSource.VOICE_RECOGNITION, LISTENING_AUDIO_SOURCE)
    }

    @Test
    fun `audio focus lease stays balanced across overlapping utterances and failures`() =
        runTest {
            var acquires = 0
            var releases = 0
            var grant = true
            val lease =
                AudioFocusLease {
                    acquires++
                    if (grant) {
                        { releases++ }
                    } else {
                        null
                    }
                }
            val playback =
                SpeechPlayback(this, {}) { speaking ->
                    if (speaking) lease.acquire() else lease.release()
                }

            // Failed focus grant does not block later retries.
            grant = false
            lease.acquire()
            assertFalse(lease.held)
            assertEquals(1, acquires)
            assertEquals(0, releases)

            // Overlapping speech keeps a single focus grant until playback completes.
            grant = true
            playback.start(10) { true }
            val first = playback.activeId
            assertTrue(lease.held)
            assertEquals(2, acquires)
            assertEquals(0, releases)

            playback.start(10) { true }
            val second = playback.activeId
            assertTrue(lease.held)
            assertEquals(2, acquires)
            assertEquals(0, releases)

            playback.finished(first)
            advanceTimeBy(300)
            assertTrue(lease.held)
            assertEquals(0, releases)

            playback.finished(second)
            advanceUntilIdle()
            assertFalse(lease.held)
            assertEquals(1, releases)

            // Extra release is a no-op; failed play immediately releases focus.
            lease.release()
            assertEquals(1, releases)

            playback.start(5) { false }
            assertFalse(lease.held)
            assertEquals(3, acquires)
            assertEquals(2, releases)
        }
}
