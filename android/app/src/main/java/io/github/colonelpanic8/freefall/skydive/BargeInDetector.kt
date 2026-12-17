package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.os.SystemClock

/**
 * Detects sustained microphone speech energy while TTS is speaking so the user can talk over
 * Freefall and immediately cut off playback without false triggers from brief clicks or room hum.
 */
internal class BargeInDetector(
    private val clockMs: () -> Long = SystemClock::elapsedRealtime,
) {
    private val lock = Any()
    private var armed = false
    private var armedAtMs = 0L
    private var graceMs = DEFAULT_GRACE_MS
    private var thresholdRms = HEADPHONES_THRESHOLD_RMS
    private var requiredFrames = DEFAULT_REQUIRED_FRAMES
    private var consecutiveFrames = 0
    private var onTrigger: (() -> Unit)? = null

    fun arm(
        thresholdRms: Double = HEADPHONES_THRESHOLD_RMS,
        graceMs: Long = DEFAULT_GRACE_MS,
        requiredFrames: Int = DEFAULT_REQUIRED_FRAMES,
        onTrigger: () -> Unit,
    ) {
        synchronized(lock) {
            this.armed = true
            this.armedAtMs = clockMs()
            this.graceMs = graceMs
            this.thresholdRms = thresholdRms
            this.requiredFrames = requiredFrames.coerceAtLeast(1)
            this.consecutiveFrames = 0
            this.onTrigger = onTrigger
        }
    }

    fun disarm() {
        synchronized(lock) {
            armed = false
            consecutiveFrames = 0
            onTrigger = null
        }
    }

    fun observeRms(rms: Double) {
        val callback =
            synchronized(lock) {
                if (!armed) return
                if (clockMs() - armedAtMs < graceMs) return
                if (rms >= thresholdRms) {
                    consecutiveFrames++
                    if (consecutiveFrames >= requiredFrames) {
                        armed = false
                        consecutiveFrames = 0
                        val cb = onTrigger
                        onTrigger = null
                        cb
                    } else {
                        null
                    }
                } else {
                    consecutiveFrames = 0
                    null
                }
            }
        callback?.invoke()
    }

    companion object {
        const val HEADPHONES_THRESHOLD_RMS = 900.0
        const val SPEAKER_THRESHOLD_RMS = 1800.0
        const val DEFAULT_GRACE_MS = 180L
        const val DEFAULT_REQUIRED_FRAMES = 10
    }
}

/**
 * Returns true when audio output is routed to a private/external personal device (wired headset,
 * Bluetooth headset/headphones, USB headset, or hearing aid) with no speaker-to-mic acoustic loop.
 */
internal fun hasPrivateAudioOutput(context: Context): Boolean {
    val audio = context.getSystemService(AudioManager::class.java) ?: return false
    val outputs = audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
    return outputs.any { device ->
        when (device.type) {
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
            -> {
                true
            }

            else -> {
                (Build.VERSION.SDK_INT >= 29 && device.type == AudioDeviceInfo.TYPE_HEARING_AID) ||
                    (Build.VERSION.SDK_INT >= 31 && device.type == AudioDeviceInfo.TYPE_BLE_HEADSET)
            }
        }
    }
}
