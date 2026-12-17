package io.github.colonelpanic8.freefall.skydive

import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.os.SystemClock
import androidx.annotation.RequiresApi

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

internal fun AudioManager.privateRoute(attributes: AudioAttributes): Boolean {
    if (Build.VERSION.SDK_INT < 33) return false
    return runCatching {
        privateOutputs(getAudioDevicesForAttributes(attributes).map { it.type })
    }.getOrDefault(false)
}

@RequiresApi(33)
internal fun privateOutputs(types: List<Int>): Boolean =
    types.isNotEmpty() &&
        types.all {
            it == AudioDeviceInfo.TYPE_WIRED_HEADSET || it == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
                it == AudioDeviceInfo.TYPE_USB_HEADSET || it == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP ||
                it == AudioDeviceInfo.TYPE_BLUETOOTH_SCO || it == AudioDeviceInfo.TYPE_HEARING_AID ||
                it == AudioDeviceInfo.TYPE_BLE_HEADSET
        }
