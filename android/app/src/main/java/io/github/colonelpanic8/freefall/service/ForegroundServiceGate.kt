package io.github.colonelpanic8.freefall.service

import kotlinx.coroutines.CompletableDeferred

internal enum class ServiceCoverage { NONE, SHORT_SERVICE, LONG_RUNNING }

internal data class ServiceBinding(
    val coverage: ServiceCoverage,
    val microphone: Boolean,
)

/** Main-thread owner. Even a retired start must enter the foreground when Android delivers it. */
internal class ForegroundServiceGate {
    class Request(
        val id: Long,
    ) {
        val promoted = CompletableDeferred<ServiceBinding>()

        @Volatile var binding: ServiceBinding? = null
    }

    private val pending = mutableSetOf<Long>()

    @Volatile var current: Request? = null
        private set

    val canStop get() = current == null && pending.isEmpty()

    fun starting(id: Long): Request {
        check(pending.add(id))
        current?.promoted?.cancel()
        return Request(id).also { current = it }
    }

    fun delivered(
        id: Long,
        binding: ServiceBinding,
    ) {
        if (!pending.remove(id)) return
        val request = current?.takeIf { it.id == id } ?: return
        request.binding = binding
        request.promoted.complete(binding)
    }

    fun stop(id: Long): Boolean {
        if (current?.id != id) return false
        current?.promoted?.cancel()
        current = null
        return canStop
    }
}
