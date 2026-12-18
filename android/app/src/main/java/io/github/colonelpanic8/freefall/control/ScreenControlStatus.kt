package io.github.colonelpanic8.freefall.control

data class ScreenRouteStatus(
    val id: String,
    val label: String,
    val health: Health,
    val detail: String,
) {
    enum class Health {
        READY,
        SETUP_NEEDED,
        ERROR,
    }
}

data class ScreenControlStatus(
    val routes: List<ScreenRouteStatus> = emptyList(),
    val shizukuAccess: String? = null,
    val virtualDisplayStatus: String? = null,
) {
    val shizukuReady: Boolean get() = shizukuAccess == ShizukuControlHost.ALLOWED

    val activeRoute: ScreenRouteStatus?
        get() = routes.firstOrNull { it.health == ScreenRouteStatus.Health.READY }

    val ready: Boolean
        get() = activeRoute != null
}

internal class ShizukuRouteTracker {
    private val errors = mutableMapOf<String, String>()
    private var lastAccess: String? = null

    fun report(
        routeName: String,
        error: String?,
    ) {
        if (error == null) {
            errors.remove(routeName)
            return
        }
        val isShizuku = routeName == "shizuku" || routeName == "shizuku-virtual"
        if (isShizuku && ShizukuControlHost.isAccessStatusMessage(error)) {
            errors.remove(routeName)
            return
        }
        errors[routeName] = error
    }

    fun clearShizuku() {
        errors.remove("shizuku")
        errors.remove("shizuku-virtual")
    }

    /** Returns true when Shizuku transitioned from unavailable back to [ShizukuControlHost.ALLOWED]. */
    fun onAccessUpdated(access: String?): Boolean {
        val recovered = lastAccess != null && lastAccess != ShizukuControlHost.ALLOWED && access == ShizukuControlHost.ALLOWED
        lastAccess = access
        if (recovered) clearShizuku()
        return recovered
    }

    fun probe(
        access: String?,
        virtualDisplay: Boolean,
    ): ScreenRouteStatus {
        if (access == null) {
            return ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.SETUP_NEEDED, "Requires Android 11 or later.")
        }
        val errorKey = if (virtualDisplay) "shizuku-virtual" else "shizuku"
        val lastErr = errors[errorKey]
        return when {
            access != ShizukuControlHost.ALLOWED -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.SETUP_NEEDED, access)
            }

            lastErr != null -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.ERROR, lastErr)
            }

            else -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.READY, access)
            }
        }
    }
}
