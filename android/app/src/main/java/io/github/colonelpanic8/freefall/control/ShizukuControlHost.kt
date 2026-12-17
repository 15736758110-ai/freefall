package io.github.colonelpanic8.freefall.control

import android.annotation.SuppressLint
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.IBinder
import androidx.activity.ComponentActivity
import androidx.lifecycle.Lifecycle
import io.github.colonelpanic8.freefall.skydive.ScreenFrame
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.lang.ref.WeakReference

class ShizukuUnavailableException(
    message: String,
) : Exception(message)

internal interface ShizukuBridge {
    fun addListeners(
        onPermissionResult: (requestCode: Int, granted: Boolean) -> Unit,
        onBinderDead: () -> Unit,
        onBinderReceived: () -> Unit,
    )

    fun isInstalled(): Boolean

    fun openApp(): Boolean

    fun isPreV11(): Boolean

    fun pingBinder(): Boolean

    fun permissionGranted(): Boolean

    fun requestPermission(requestCode: Int)

    fun bindUserService(connection: ServiceConnection)

    fun unbindUserService(connection: ServiceConnection)

    fun isServiceAlive(service: IDeviceControl): Boolean = service.asBinder().isBinderAlive
}

@SuppressLint("NewApi")
private class AndroidShizukuBridge(
    private val applicationContext: Context,
) : ShizukuBridge {
    private val serviceArgs =
        rikka.shizuku.Shizuku
            .UserServiceArgs(ComponentName(applicationContext.packageName, ShizukuControlUserService::class.java.name))
            .daemon(false)
            .processNameSuffix("device_control")
            .tag("freefall-device-control")
            .version(3)

    private var permissionListener: rikka.shizuku.Shizuku.OnRequestPermissionResultListener? = null
    private var binderDeadListener: rikka.shizuku.Shizuku.OnBinderDeadListener? = null
    private var binderReceivedListener: rikka.shizuku.Shizuku.OnBinderReceivedListener? = null

    override fun addListeners(
        onPermissionResult: (requestCode: Int, granted: Boolean) -> Unit,
        onBinderDead: () -> Unit,
        onBinderReceived: () -> Unit,
    ) {
        permissionListener =
            rikka.shizuku.Shizuku.OnRequestPermissionResultListener { requestCode, grantResult ->
                onPermissionResult(requestCode, grantResult == PackageManager.PERMISSION_GRANTED)
            }
        binderDeadListener = rikka.shizuku.Shizuku.OnBinderDeadListener { onBinderDead() }
        binderReceivedListener = rikka.shizuku.Shizuku.OnBinderReceivedListener { onBinderReceived() }
        rikka.shizuku.Shizuku.addRequestPermissionResultListener(checkNotNull(permissionListener))
        rikka.shizuku.Shizuku.addBinderDeadListener(checkNotNull(binderDeadListener))
        rikka.shizuku.Shizuku.addBinderReceivedListenerSticky(checkNotNull(binderReceivedListener))
    }

    override fun isInstalled(): Boolean =
        try {
            applicationContext.packageManager.getApplicationInfo(SHIZUKU_PACKAGE, 0)
            true
        } catch (_: PackageManager.NameNotFoundException) {
            false
        }

    override fun openApp(): Boolean {
        val intent =
            applicationContext.packageManager
                .getLaunchIntentForPackage(SHIZUKU_PACKAGE)
                ?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                ?: return false
        return runCatching {
            applicationContext.startActivity(intent)
            true
        }.getOrDefault(false)
    }

    override fun isPreV11(): Boolean = runCatching { rikka.shizuku.Shizuku.isPreV11() }.getOrDefault(false)

    override fun pingBinder(): Boolean = runCatching { rikka.shizuku.Shizuku.pingBinder() }.getOrDefault(false)

    override fun permissionGranted(): Boolean =
        runCatching { rikka.shizuku.Shizuku.checkSelfPermission() }.getOrNull() == PackageManager.PERMISSION_GRANTED

    override fun requestPermission(requestCode: Int) {
        rikka.shizuku.Shizuku.requestPermission(requestCode)
    }

    override fun bindUserService(connection: ServiceConnection) {
        rikka.shizuku.Shizuku.bindUserService(serviceArgs, connection)
    }

    override fun unbindUserService(connection: ServiceConnection) {
        rikka.shizuku.Shizuku.unbindUserService(serviceArgs, connection, true)
    }

    private companion object {
        const val SHIZUKU_PACKAGE = "moe.shizuku.privileged.api"
    }
}

@SuppressLint("NewApi")
class ShizukuControlHost internal constructor(
    private val bridge: ShizukuBridge,
    private val mainDispatcher: CoroutineDispatcher = Dispatchers.Main.immediate,
    private val bindTimeoutMillis: Long = BIND_TIMEOUT_MILLIS,
    private val foregroundSurfaceOverride: (() -> Boolean)? = null,
    onAccessChanged: () -> Unit = {},
) {
    constructor(
        context: Context,
        onAccessChanged: () -> Unit = {},
    ) : this(
        bridge = AndroidShizukuBridge(context.applicationContext),
        onAccessChanged = onAccessChanged,
    )

    @Volatile
    private var onAccessChanged: () -> Unit = onAccessChanged

    @Volatile
    private var listenersRegistered = false

    private var surface: WeakReference<ComponentActivity>? = null
    private var service: IDeviceControl? = null
    private var pendingPermission: CompletableDeferred<Boolean>? = null
    private var pendingBinding: CompletableDeferred<IDeviceControl>? = null
    private var permissionDenied = false

    private val connection =
        object : ServiceConnection {
            override fun onServiceConnected(
                name: ComponentName,
                binder: IBinder,
            ) {
                onHelperConnected(IDeviceControl.Stub.asInterface(binder))
            }

            override fun onServiceDisconnected(name: ComponentName) {
                service = null
            }
        }

    init {
        bridge.addListeners(
            onPermissionResult = { requestCode, granted ->
                if (requestCode != PERMISSION_REQUEST_CODE) return@addListeners
                permissionDenied = !granted
                pendingPermission?.complete(granted)
                notifyAccessChanged()
            },
            onBinderDead = {
                service = null
                pendingPermission?.completeExceptionally(ShizukuUnavailableException(SERVER_STOPPED))
                pendingBinding?.completeExceptionally(ShizukuUnavailableException(SERVER_STOPPED))
                notifyAccessChanged()
            },
            onBinderReceived = {
                notifyAccessChanged()
            },
        )
        listenersRegistered = true
    }

    fun setOnAccessChanged(listener: () -> Unit) {
        onAccessChanged = listener
    }

    private fun notifyAccessChanged() {
        if (listenersRegistered) {
            onAccessChanged()
        }
    }

    internal fun onHelperConnected(connected: IDeviceControl) {
        service = connected
        pendingBinding?.complete(connected)
    }

    fun attach(activity: ComponentActivity) {
        surface = WeakReference(activity)
    }

    fun detach(activity: ComponentActivity) {
        if (surface?.get() === activity) surface = null
    }

    fun onHostResumed() {
        if (bridge.pingBinder() && bridge.permissionGranted()) {
            permissionDenied = false
            pendingPermission?.complete(true)
        }
    }

    fun openShizukuApp(): Boolean = bridge.openApp()

    suspend fun unavailableReason(): String? =
        withContext(mainDispatcher) {
            when {
                !bridge.pingBinder() -> if (bridge.isInstalled()) SERVER_STOPPED else NOT_INSTALLED
                bridge.isPreV11() -> UPDATE_SHIZUKU
                bridge.permissionGranted() -> null
                permissionDenied -> PERMISSION_DENIED
                !hasForegroundSurface() -> SURFACE_REQUIRED
                else -> null
            }
        }

    suspend fun accessStatus(): String =
        withContext(mainDispatcher) {
            when {
                !bridge.pingBinder() -> if (bridge.isInstalled()) SERVER_STOPPED else NOT_INSTALLED
                bridge.isPreV11() -> UPDATE_SHIZUKU
                bridge.permissionGranted() -> ALLOWED
                else -> NOT_ALLOWED
            }
        }

    suspend fun requestAccess(): String =
        withContext(mainDispatcher) {
            try {
                requireService(interactive = true)
                ALLOWED
            } catch (error: ShizukuUnavailableException) {
                error.message ?: accessStatus()
            }
        }

    suspend fun restartHelper() {
        withContext(mainDispatcher) {
            service = null
            pendingBinding?.cancel()
            pendingBinding = null
            runCatching { bridge.unbindUserService(connection) }.getOrNull()
            delay(HELPER_EXIT_MILLIS)
            requireService(interactive = true)
        }
    }

    suspend fun command(
        method: String,
        params: JsonObject,
        timeoutMillis: Long = TIMEOUT_MILLIS,
    ): String {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return withContext(Dispatchers.IO) { helper.command(method, params.toString(), timeoutMillis) }
    }

    internal suspend fun videoFrame(): ScreenFrame {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return withContext(Dispatchers.IO) {
            val size = IntArray(2)
            val bitmap = helper.videoFrame(size, TIMEOUT_MILLIS)
            ScreenFrame(bitmap, size[0], size[1])
        }
    }

    suspend fun openVirtualDisplay(
        width: Int = VIRTUAL_WIDTH,
        height: Int = VIRTUAL_HEIGHT,
        densityDpi: Int = VIRTUAL_DENSITY_DPI,
    ): Int {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return withContext(Dispatchers.IO) { helper.openVirtualDisplay(width, height, densityDpi, TIMEOUT_MILLIS) }
    }

    suspend fun closeVirtualDisplay() {
        val helper = withContext(mainDispatcher) { service?.takeIf { bridge.isServiceAlive(it) } } ?: return
        withContext(Dispatchers.IO) {
            runCatching { helper.closeVirtualDisplay() }
        }
    }

    suspend fun virtualCommand(
        method: String,
        params: JsonObject,
        timeoutMillis: Long = TIMEOUT_MILLIS,
    ): String {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return withContext(Dispatchers.IO) { helper.virtualCommand(method, params.toString(), timeoutMillis) }
    }

    internal suspend fun virtualVideoFrame(): ScreenFrame {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return withContext(Dispatchers.IO) {
            val size = IntArray(2)
            val bitmap = helper.virtualVideoFrame(size, TIMEOUT_MILLIS)
            ScreenFrame(bitmap, size[0], size[1])
        }
    }

    fun asTransport(): ScreenTransport =
        object : ScreenTransport {
            override suspend fun command(command: PortalCommand) {
                val raw = command(command.method, command.params, TIMEOUT_MILLIS)
                val reply = Json.parseToJsonElement(raw).jsonObject
                if (reply["ok"]?.jsonPrimitive?.booleanOrNull != true) {
                    throw PortalCommandFailure(reply["detail"]?.jsonPrimitive?.contentOrNull.orEmpty())
                }
            }

            override suspend fun screenshot(): ByteArray {
                error("Use videoFrame() for Shizuku screen capture.")
            }
        }

    fun asVirtualTransport(): ScreenTransport =
        object : ScreenTransport {
            override suspend fun command(command: PortalCommand) {
                val raw = virtualCommand(command.method, command.params, TIMEOUT_MILLIS)
                val reply = Json.parseToJsonElement(raw).jsonObject
                if (reply["ok"]?.jsonPrimitive?.booleanOrNull != true) {
                    throw PortalCommandFailure(reply["detail"]?.jsonPrimitive?.contentOrNull.orEmpty())
                }
            }

            override suspend fun screenshot(): ByteArray {
                error("Use virtualVideoFrame() for Shizuku virtual display capture.")
            }
        }

    private suspend fun requireService(interactive: Boolean): IDeviceControl {
        if (!bridge.pingBinder()) {
            throw ShizukuUnavailableException(if (bridge.isInstalled()) SERVER_STOPPED else NOT_INSTALLED)
        }
        if (bridge.isPreV11()) {
            throw ShizukuUnavailableException(UPDATE_SHIZUKU)
        }
        if (!bridge.permissionGranted()) {
            if (!hasForegroundSurface()) throw ShizukuUnavailableException(SURFACE_REQUIRED)
            if (!requestPermission(replaceExisting = interactive)) throw ShizukuUnavailableException(PERMISSION_DENIED)
        } else {
            permissionDenied = false
        }
        service?.takeIf { bridge.isServiceAlive(it) }?.let { return it }
        pendingBinding?.let { return awaitBinding(it) }
        val binding = CompletableDeferred<IDeviceControl>()
        pendingBinding = binding
        binding.invokeOnCompletion { if (pendingBinding === binding) pendingBinding = null }
        try {
            bridge.bindUserService(connection)
        } catch (error: Exception) {
            binding.completeExceptionally(ShizukuUnavailableException(error.message ?: SERVER_STOPPED))
        }
        return awaitBinding(binding)
    }

    private suspend fun awaitBinding(binding: CompletableDeferred<IDeviceControl>): IDeviceControl {
        val connected = withTimeoutOrNull(bindTimeoutMillis) { binding.await() }
        if (connected != null) return connected
        binding.cancel()
        runCatching { bridge.unbindUserService(connection) }.getOrNull()
        throw ShizukuUnavailableException(HELPER_TIMEOUT)
    }

    private suspend fun requestPermission(replaceExisting: Boolean): Boolean {
        if (replaceExisting) {
            pendingPermission?.cancel()
            pendingPermission = null
        } else {
            pendingPermission?.let { return it.await() }
        }
        permissionDenied = false
        val permission = CompletableDeferred<Boolean>()
        pendingPermission = permission
        permission.invokeOnCompletion { if (pendingPermission === permission) pendingPermission = null }
        try {
            bridge.requestPermission(PERMISSION_REQUEST_CODE)
        } catch (error: Exception) {
            permission.completeExceptionally(ShizukuUnavailableException(error.message ?: SERVER_STOPPED))
        }
        return permission.await()
    }

    private fun hasForegroundSurface(): Boolean {
        foregroundSurfaceOverride?.let { return it() }
        val activity = surface?.get() ?: return false
        return activity.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
    }

    companion object {
        const val NOT_INSTALLED = "Shizuku is not installed. Install and start Shizuku to let Freefall control the screen."
        const val SERVER_STOPPED = "Shizuku is not running. Start it in Shizuku, then return to Freefall."
        const val UPDATE_SHIZUKU = "Update Shizuku to version 11 or newer to let Freefall control the screen."
        const val PERMISSION_DENIED = "Shizuku access was denied. Allow Freefall in Shizuku before trying again."
        const val SURFACE_REQUIRED = "Open Freefall once to allow Shizuku access."
        const val HELPER_TIMEOUT = "Shizuku did not start Freefall's helper in time. Restart Shizuku and try again."
        const val ALLOWED = "Shizuku is running and Freefall is allowed."
        const val NOT_ALLOWED = "Shizuku is running, but Freefall has not been allowed yet."

        internal const val PERMISSION_REQUEST_CODE = 62119
        private const val HELPER_EXIT_MILLIS = 300L
        private const val BIND_TIMEOUT_MILLIS = 10_000L
        private const val TIMEOUT_MILLIS = 15_000L
        private const val VIRTUAL_WIDTH = 720
        private const val VIRTUAL_HEIGHT = 1600
        private const val VIRTUAL_DENSITY_DPI = 320
    }
}
