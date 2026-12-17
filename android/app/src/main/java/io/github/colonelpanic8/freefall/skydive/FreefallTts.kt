package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioAttributes
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import android.util.Log
import java.util.UUID

/**
 * Lazily initialized on-device Android [TextToSpeech] wrapper for reading Skydive replies aloud
 * (especially during locked/virtual-display sessions). Reports active speech via [onSpeakingChanged]
 * so the caller can gate the live microphone and prevent acoustic echo loops.
 */
internal class FreefallTts(
    context: Context,
    private val onSpeakingChanged: (Boolean) -> Unit = {},
) {
    private val appContext = context.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())
    private val lock = Any()

    private var engine: TextToSpeech? = null
    private var ready = false
    private var failed = false
    private var closed = false
    private var pendingText: String? = null
    private var pendingVoiceCommunication: Boolean = false
    private var voiceCommunicationUsage: Boolean = false
    private var lastSpokenText: String? = null
    private var activeUtteranceId: String? = null
    private var speaking = false

    private val releaseGate =
        Runnable {
            val notify =
                synchronized(lock) {
                    if (speaking && activeUtteranceId == null) {
                        speaking = false
                        true
                    } else {
                        false
                    }
                }
            if (notify) onSpeakingChanged(false)
        }

    fun speak(
        rawText: String,
        useVoiceCommunicationUsage: Boolean = false,
    ) {
        val text = rawText.replace(Regex("\\s+"), " ").trim()
        if (text.isEmpty()) return
        synchronized(lock) {
            if (closed || failed) return
            if (text == lastSpokenText && speaking) return
            lastSpokenText = text
            if (!ready) {
                pendingText = text
                pendingVoiceCommunication = useVoiceCommunicationUsage
                ensureEngineLocked()
                return
            }
            applyAudioAttributesLocked(useVoiceCommunicationUsage)
            speakNowLocked(text)
        }
    }

    fun stop() {
        val notify =
            synchronized(lock) {
                pendingText = null
                activeUtteranceId = null
                runCatching { engine?.stop() }.getOrNull()
                mainHandler.removeCallbacks(releaseGate)
                if (speaking) {
                    speaking = false
                    true
                } else {
                    false
                }
            }
        if (notify) onSpeakingChanged(false)
    }

    fun close() {
        val toShutdown: TextToSpeech?
        val notify: Boolean
        synchronized(lock) {
            if (closed) return
            closed = true
            pendingText = null
            activeUtteranceId = null
            mainHandler.removeCallbacks(releaseGate)
            notify = speaking
            speaking = false
            toShutdown = engine
            engine = null
            ready = false
        }
        if (notify) onSpeakingChanged(false)
        if (toShutdown != null) {
            runCatching {
                toShutdown.stop()
                toShutdown.shutdown()
            }.onFailure { Log.w(TAG, "TTS shutdown failed", it) }
        }
    }

    private fun ensureEngineLocked() {
        if (engine != null || closed || failed) return
        try {
            engine =
                TextToSpeech(appContext) { status ->
                    onEngineInit(status)
                }
        } catch (error: Exception) {
            Log.w(TAG, "Could not initialize TextToSpeech", error)
            failed = true
            pendingText = null
        }
    }

    private fun onEngineInit(status: Int) {
        synchronized(lock) {
            val current = engine
            if (closed || current == null) {
                runCatching { current?.shutdown() }.getOrNull()
                return
            }
            if (status != TextToSpeech.SUCCESS) {
                Log.w(TAG, "TextToSpeech init failed with status=$status")
                failed = true
                pendingText = null
                return
            }
            applyAudioAttributesLocked(pendingVoiceCommunication, force = true)
            current.setOnUtteranceProgressListener(
                object : UtteranceProgressListener() {
                    override fun onStart(utteranceId: String?) {
                        onUtteranceStarted(utteranceId)
                    }

                    override fun onDone(utteranceId: String?) {
                        onUtteranceFinished(utteranceId)
                    }

                    @Deprecated("Deprecated in Java")
                    override fun onError(utteranceId: String?) {
                        onUtteranceFinished(utteranceId)
                    }

                    override fun onError(
                        utteranceId: String?,
                        errorCode: Int,
                    ) {
                        onUtteranceFinished(utteranceId)
                    }

                    override fun onStop(
                        utteranceId: String?,
                        interrupted: Boolean,
                    ) {
                        onUtteranceFinished(utteranceId)
                    }
                },
            )
            ready = true
            val queued = pendingText
            pendingText = null
            if (!queued.isNullOrBlank()) {
                speakNowLocked(queued)
            }
        }
    }

    private fun applyAudioAttributesLocked(
        useVoiceCommunication: Boolean,
        force: Boolean = false,
    ) {
        val current = engine ?: return
        if (!force && voiceCommunicationUsage == useVoiceCommunication) return
        voiceCommunicationUsage = useVoiceCommunication
        runCatching {
            val usage =
                when {
                    useVoiceCommunication -> AudioAttributes.USAGE_VOICE_COMMUNICATION
                    Build.VERSION.SDK_INT >= 26 -> AudioAttributes.USAGE_ASSISTANT
                    else -> AudioAttributes.USAGE_MEDIA
                }
            current.setAudioAttributes(
                AudioAttributes
                    .Builder()
                    .setUsage(usage)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build(),
            )
        }.onFailure { Log.w(TAG, "Could not set TTS audio attributes", it) }
    }

    private fun speakNowLocked(text: String) {
        val current = engine ?: return
        val utteranceId = "ff_" + UUID.randomUUID().toString()
        activeUtteranceId = utteranceId
        mainHandler.removeCallbacks(releaseGate)
        val shouldNotifyStart = !speaking
        speaking = true
        val status =
            runCatching {
                current.speak(text, TextToSpeech.QUEUE_FLUSH, null, utteranceId)
            }.getOrDefault(TextToSpeech.ERROR)
        if (status != TextToSpeech.SUCCESS) {
            activeUtteranceId = null
            speaking = false
            return
        }
        if (shouldNotifyStart) {
            mainHandler.post { onSpeakingChanged(true) }
        }
    }

    private fun onUtteranceStarted(utteranceId: String?) {
        val notify =
            synchronized(lock) {
                if (closed || utteranceId != activeUtteranceId) return
                mainHandler.removeCallbacks(releaseGate)
                if (!speaking) {
                    speaking = true
                    true
                } else {
                    false
                }
            }
        if (notify) mainHandler.post { onSpeakingChanged(true) }
    }

    private fun onUtteranceFinished(utteranceId: String?) {
        synchronized(lock) {
            if (utteranceId == null || utteranceId == activeUtteranceId) {
                activeUtteranceId = null
                mainHandler.removeCallbacks(releaseGate)
                mainHandler.postDelayed(releaseGate, ECHO_TAIL_MILLIS)
            }
        }
    }

    private companion object {
        const val TAG = "FreefallTts"
        const val ECHO_TAIL_MILLIS = 250L
    }
}
