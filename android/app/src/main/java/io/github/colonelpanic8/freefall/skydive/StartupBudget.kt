package io.github.colonelpanic8.freefall.skydive

import kotlinx.coroutines.withTimeoutOrNull

/** One deadline from the first foreground-service request through the first live microphone buffer. */
internal class StartupBudget(
    private val now: () -> Long,
    private val report: (String, Long) -> Unit,
    private val timeoutMillis: Long = 20_000L,
) {
    @Volatile private var started = now()

    fun restart() {
        started = now()
    }

    val remainingMillis get() = (started + timeoutMillis - now()).coerceAtLeast(0L)

    @Volatile var stage = "Starting Freefall"
        private set

    fun mark(label: String) {
        stage = label
        report(label, now() - started)
    }

    fun failure() = SkydiveFailure("$stage timed out. Check the connection and try again.")

    suspend fun <T : Any> run(
        label: String,
        limitMillis: Long,
        action: suspend () -> T,
    ): T {
        mark(label)
        val limit = minOf(remainingMillis, limitMillis)
        val deadline = now() + limit
        val result = withTimeoutOrNull(limit) { action() } ?: throw failure()
        if (now() >= deadline || remainingMillis == 0L) throw failure()
        return result
    }
}
