package io.github.colonelpanic8.freefall.skydive

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** All changes run on the main dispatcher, including engine callbacks and the echo tail. */
internal class SpeechPlayback(
    private val scope: CoroutineScope,
    private val stopEngine: () -> Unit,
    private val speakingChanged: (Boolean) -> Unit,
) {
    private var generation = 0L
    private var timeout: Job? = null
    var activeId: String? = null
        private set

    fun start(
        length: Int,
        play: (String) -> Boolean,
    ) {
        timeout?.cancel()
        val id = "ff_${++generation}"
        activeId = id
        speakingChanged(true)
        if (!play(id)) {
            stop()
            return
        }
        timeout =
            scope.launch {
                delay((5_000L + length * 150L).coerceAtMost(120_000L))
                if (activeId == id) stop()
            }
    }

    fun finished(id: String?) {
        if (id == null || activeId != id) return
        timeout?.cancel()
        timeout =
            scope.launch {
                delay(250L)
                if (activeId == id) release()
            }
    }

    fun stop() {
        if (activeId == null) return
        timeout?.cancel()
        stopEngine()
        release()
    }

    private fun release() {
        activeId = null
        speakingChanged(false)
    }
}
