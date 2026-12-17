package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.MediaRecorder
import org.webrtc.PeerConnectionFactory
import org.webrtc.ScreenEncoderFactory
import org.webrtc.audio.JavaAudioDeviceModule
import java.util.concurrent.locks.LockSupport

internal data class ListeningAudioConfig(
    val audioSource: Int,
    val useHardwareAcousticEchoCanceler: Boolean,
    val useHardwareNoiseSuppressor: Boolean,
) {
    companion object {
        /**
         * Use [MediaRecorder.AudioSource.VOICE_RECOGNITION] without hardware AEC by default so
         * Android does not engage VoIP / speakerphone DSP or downgrade media playback while
         * Freefall is listening. Only request [MediaRecorder.AudioSource.VOICE_COMMUNICATION] +
         * hardware AEC when speakerphone barge-in explicitly needs echo cancellation.
         */
        fun forSession(speakerBargeIn: Boolean): ListeningAudioConfig =
            ListeningAudioConfig(
                audioSource =
                    if (speakerBargeIn) {
                        MediaRecorder.AudioSource.VOICE_COMMUNICATION
                    } else {
                        MediaRecorder.AudioSource.VOICE_RECOGNITION
                    },
                useHardwareAcousticEchoCanceler = speakerBargeIn,
                useHardwareNoiseSuppressor = true,
            )
    }
}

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
                .setAudioSource(MediaRecorder.AudioSource.VOICE_RECOGNITION)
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
        audioConfig: ListeningAudioConfig = ListeningAudioConfig.forSession(speakerBargeIn = false),
    ): PeerConnectionFactory {
        initialized
        val microphone =
            JavaAudioDeviceModule
                .builder(appContext)
                .setInputSampleRate(48_000)
                .setAudioSource(audioConfig.audioSource)
                .setEnableVolumeLogger(false)
                .setAudioBufferCallback { buffer, format, _, _, bytes, timestamp ->
                    if (format == AudioFormat.ENCODING_PCM_16BIT) screenLevel.observePcm16(buffer, bytes)
                    timestamp
                }.setUseHardwareAcousticEchoCanceler(audioConfig.useHardwareAcousticEchoCanceler)
                .setUseHardwareNoiseSuppressor(audioConfig.useHardwareNoiseSuppressor)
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
