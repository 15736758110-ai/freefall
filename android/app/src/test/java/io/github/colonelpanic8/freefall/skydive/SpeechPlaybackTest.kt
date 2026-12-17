@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.skydive

import android.media.AudioDeviceInfo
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
    fun `headphones mode rejects unknown and simultaneous speaker routes`() {
        assertFalse(privateOutputs(emptyList()))
        assertFalse(privateOutputs(listOf(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, AudioDeviceInfo.TYPE_BLUETOOTH_A2DP)))
        assertFalse(privateOutputs(listOf(AudioDeviceInfo.TYPE_USB_DEVICE)))
        assertTrue(privateOutputs(listOf(AudioDeviceInfo.TYPE_BLE_HEADSET)))
        assertTrue(privateOutputs(listOf(AudioDeviceInfo.TYPE_WIRED_HEADPHONES, AudioDeviceInfo.TYPE_USB_HEADSET)))
    }

    @Test
    fun `listening audio avoids VoIP communication mode unless speaker barge-in is enabled`() {
        val standard = ListeningAudioConfig.forSession(speakerBargeIn = false)
        assertEquals(MediaRecorder.AudioSource.VOICE_RECOGNITION, standard.audioSource)
        assertFalse(standard.useHardwareAcousticEchoCanceler)
        assertTrue(standard.useHardwareNoiseSuppressor)

        val speakerBargeIn = ListeningAudioConfig.forSession(speakerBargeIn = true)
        assertEquals(MediaRecorder.AudioSource.VOICE_COMMUNICATION, speakerBargeIn.audioSource)
        assertTrue(speakerBargeIn.useHardwareAcousticEchoCanceler)
        assertTrue(speakerBargeIn.useHardwareNoiseSuppressor)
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
