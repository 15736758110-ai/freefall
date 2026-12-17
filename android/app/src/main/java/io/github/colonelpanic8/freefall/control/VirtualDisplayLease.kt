package io.github.colonelpanic8.freefall.control

/** A close may reach Binder before the matching open, or while it is still creating a display. */
internal class VirtualDisplayLease<T : Any>(
    private val nowMillis: () -> Long,
    private val idleMillis: Long = 60_000L,
) {
    private var latestId = 0L
    private var active = false
    private var expiresAt = 0L
    private var resource: T? = null

    @Synchronized
    fun begin(id: Long): T? {
        check(id > latestId) { "Obsolete virtual display request" }
        latestId = id
        active = true
        expiresAt = nowMillis() + idleMillis
        return resource.also { resource = null }
    }

    @Synchronized
    fun attach(
        id: Long,
        display: T,
    ): Boolean {
        if (!active || id != latestId || resource != null || nowMillis() >= expiresAt) return false
        resource = display
        expiresAt = nowMillis() + idleMillis
        return true
    }

    @Synchronized
    fun acquire(id: Long): T {
        check(active && id == latestId && nowMillis() < expiresAt) { "Virtual display lease has ended" }
        expiresAt = nowMillis() + idleMillis
        return checkNotNull(resource) { "Virtual display is not ready" }
    }

    @Synchronized
    fun retire(id: Long): T? {
        if (id < latestId) return null
        latestId = id
        active = false
        return resource.also { resource = null }
    }

    @Synchronized
    fun expire(): T? = if (active && nowMillis() >= expiresAt) retire(latestId) else null
}
