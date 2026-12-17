package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioAttributes
import android.os.Build
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import android.util.Log
import androidx.annotation.MainThread
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

internal class FreefallTts(
    context: Context,
    onSpeakingChanged: (Boolean) -> Unit = {},
) {
    private val app = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private var engine: TextToSpeech? = null
    private var ready = false
    private var closed = false
    private var latest: String? = null
    private val playback = SpeechPlayback(scope, { withEngine { stop() } }, onSpeakingChanged)
    val activeId get() = playback.activeId
    val attributes: AudioAttributes =
        AudioAttributes
            .Builder()
            .setUsage(if (Build.VERSION.SDK_INT >= 26) AudioAttributes.USAGE_ASSISTANT else AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()

    @MainThread
    fun speak(rawText: String) {
        val text = rawText.replace(Regex("\\s+"), " ").trim()
        if (closed || text.isEmpty() || (latest == text && activeId != null)) return
        latest = text
        if (ready) {
            play(text)
        } else if (engine == null) {
            engine =
                runCatching {
                    TextToSpeech(app) { status -> scope.launch { initialize(status) } }
                }.onFailure { Log.w(TAG, "TTS initialization failed", it) }.getOrNull()
        }
    }

    @MainThread
    fun stop() {
        latest = null
        playback.stop()
    }

    @MainThread
    fun close() {
        if (closed) return
        closed = true
        stop()
        scope.cancel()
        withEngine { shutdown() }
        engine = null
    }

    private fun withEngine(action: TextToSpeech.() -> Unit) {
        try {
            engine?.action()
        } catch (error: RuntimeException) {
            Log.w(TAG, "TTS engine unavailable", error)
        }
    }

    private fun initialize(status: Int) {
        val current = engine ?: return
        if (status != TextToSpeech.SUCCESS || current.setAudioAttributes(attributes) != TextToSpeech.SUCCESS) {
            Log.w(TAG, "TTS unavailable")
            withEngine { shutdown() }
            engine = null
            latest = null
            return
        }
        current.setOnUtteranceProgressListener(
            object : UtteranceProgressListener() {
                override fun onStart(utteranceId: String?) = Unit

                override fun onDone(utteranceId: String?) {
                    scope.launch { playback.finished(utteranceId) }
                }

                @Deprecated("Deprecated in Java")
                override fun onError(utteranceId: String?) = onDone(utteranceId)

                override fun onError(
                    utteranceId: String?,
                    errorCode: Int,
                ) = onDone(utteranceId)

                override fun onStop(
                    utteranceId: String?,
                    interrupted: Boolean,
                ) = onDone(utteranceId)
            },
        )
        ready = true
        latest?.let(::play)
    }

    private fun play(text: String) {
        playback.start(text.length) { id ->
            runCatching { engine?.speak(text, TextToSpeech.QUEUE_FLUSH, null, id) == TextToSpeech.SUCCESS }
                .getOrDefault(false)
        }
    }

    private companion object {
        const val TAG = "FreefallTts"
    }
}
