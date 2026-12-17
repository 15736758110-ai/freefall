package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.MediaRecorder
import org.webrtc.PeerConnectionFactory
import org.webrtc.ScreenEncoderFactory
import org.webrtc.audio.JavaAudioDeviceModule
import java.util.concurrent.locks.LockSupport

internal const val LISTENING_AUDIO_SOURCE = MediaRecorder.AudioSource.VOICE_RECOGNITION

/** Lazily owns native WebRTC PeerConnectionFactories for screen-only and listening sessions. */
class ScreenWebRtcFactory(
    context: Context,
) {
    private val appContext = context.applicationContext

    private val initialized by lazy {
        PeerConnectionFactory.initialize(
            PeerConnectionFactory.InitializationOptions
                .builder(appContext)
                .createInitializationOptions(),
        )
    }

    internal val screenFactory: PeerConnectionFactory by lazy {
        initialized
        var nextBuffer = 0L
        val silence =
            JavaAudioDeviceModule
                .builder(appContext)
                .setSampleRate(48_000)
                .setAudioSource(LISTENING_AUDIO_SOURCE)
                .setUseHardwareAcousticEchoCanceler(false)
                .setUseHardwareNoiseSuppressor(false)
                .setEnableVolumeLogger(false)
                .setAudioBufferCallback { _, _, _, _, _, _ ->
                    val now = System.nanoTime()
                    nextBuffer = maxOf(now, nextBuffer + 10_000_000L)
                    LockSupport.parkNanos(nextBuffer - now)
                    nextBuffer
                }.createAudioDeviceModule()
        silence.setAudioRecordEnabled(false)
        silence.setMicrophoneMute(true)
        silence.setSpeakerMute(true)
        try {
            PeerConnectionFactory
                .builder()
                .setAudioDeviceModule(silence)
                .setVideoEncoderFactory(ScreenEncoderFactory())
                .createPeerConnectionFactory()
        } finally {
            silence.release()
        }
    }

    internal fun createListeningFactory(
        screenLevel: MicrophoneLevel,
        preferredInput: AudioDeviceInfo?,
    ): PeerConnectionFactory {
        initialized
        val microphone =
            JavaAudioDeviceModule
                .builder(appContext)
                .setInputSampleRate(48_000)
                .setAudioSource(LISTENING_AUDIO_SOURCE)
                .setEnableVolumeLogger(false)
                .setAudioBufferCallback { buffer, format, _, _, bytes, timestamp ->
                    if (format == AudioFormat.ENCODING_PCM_16BIT) screenLevel.observePcm16(buffer, bytes)
                    timestamp
                }.setUseHardwareAcousticEchoCanceler(false)
                .setUseHardwareNoiseSuppressor(true)
                .setAudioRecordErrorCallback(
                    object : JavaAudioDeviceModule.AudioRecordErrorCallback {
                        override fun onWebRtcAudioRecordInitError(message: String?) {
                            screenLevel.failed = true
                        }

                        override fun onWebRtcAudioRecordStartError(
                            code: JavaAudioDeviceModule.AudioRecordStartErrorCode?,
                            message: String?,
                        ) {
                            screenLevel.failed = true
                        }

                        override fun onWebRtcAudioRecordError(message: String?) {
                            screenLevel.failed = true
                        }
                    },
                ).setAudioRecordStateCallback(
                    object : JavaAudioDeviceModule.AudioRecordStateCallback {
                        override fun onWebRtcAudioRecordStart() {
                            screenLevel.reset()
                            screenLevel.failed = false
                        }

                        override fun onWebRtcAudioRecordStop() = screenLevel.reset()
                    },
                ).createAudioDeviceModule()
        microphone.setSpeakerMute(true)
        return try {
            preferredInput?.let(microphone::setPreferredInputDevice)
            PeerConnectionFactory
                .builder()
                .setAudioDeviceModule(microphone)
                .setVideoEncoderFactory(ScreenEncoderFactory())
                .createPeerConnectionFactory()
        } finally {
            microphone.release()
        }
    }
}
