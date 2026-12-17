package io.github.colonelpanic8.freefall.control

import android.annotation.SuppressLint
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.IBinder
import android.os.RemoteException
import androidx.activity.ComponentActivity
import androidx.lifecycle.Lifecycle
import io.github.colonelpanic8.freefall.skydive.FrameStamp
import io.github.colonelpanic8.freefall.skydive.ScreenFrame
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.asExecutor
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.lang.ref.WeakReference
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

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

    fun unbindUserService(
        connection: ServiceConnection,
        remove: Boolean = false,
    )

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
            .version(6)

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

    override fun unbindUserService(
        connection: ServiceConnection,
        remove: Boolean,
    ) {
        rikka.shizuku.Shizuku.unbindUserService(serviceArgs, connection, remove)
    }

    private companion object {
        const val SHIZUKU_PACKAGE = "moe.shizuku.privileged.api"
    }
}

@SuppressLint("NewApi")
class ShizukuControlHost internal constructor(
    private val bridge: ShizukuBridge,
    private val mainDispatcher: CoroutineDispatcher = Dispatchers.Main.immediate,
    ipcDispatcher: CoroutineDispatcher = mainDispatcher,
    private val bindTimeoutMillis: Long = BIND_TIMEOUT_MILLIS,
    private val foregroundSurfaceOverride: (() -> Boolean)? = null,
    onAccessChanged: () -> Unit = {},
) {
    constructor(
        context: Context,
        onAccessChanged: () -> Unit = {},
    ) : this(
        bridge = AndroidShizukuBridge(context.applicationContext),
        ipcDispatcher = Dispatchers.IO.limitedParallelism(6),
        onAccessChanged = onAccessChanged,
    )

    @Volatile
    private var onAccessChanged: () -> Unit = onAccessChanged

    @Volatile
    private var listenersRegistered = false

    private val ipcExecutor = ipcDispatcher.asExecutor()
    private var surface: WeakReference<ComponentActivity>? = null

    @Volatile private var service: IDeviceControl? = null
    private var pendingPermission: CompletableDeferred<Boolean>? = null
    private var pendingBinding: CompletableDeferred<IDeviceControl>? = null
    private var permissionDenied = false

    private var connection: ServiceConnection? = null

    private fun newConnection(): ServiceConnection =
        object : ServiceConnection {
            override fun onServiceConnected(
                name: ComponentName,
                binder: IBinder,
            ) {
                if (connection === this) onHelperConnected(IDeviceControl.Stub.asInterface(binder))
            }

            override fun onServiceDisconnected(name: ComponentName) {
                if (connection !== this) return
                service = null
                pendingBinding?.completeExceptionally(ShizukuUnavailableException(SERVER_STOPPED))
                notifyAccessChanged()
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
                connection = null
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
        val permission = pendingPermission ?: return
        CoroutineScope(mainDispatcher).launch {
            if (accessStatus() == ALLOWED && pendingPermission === permission) {
                permissionDenied = false
                permission.complete(true)
            }
        }
    }

    fun openShizukuApp(): Boolean = bridge.openApp()

    suspend fun unavailableReason(): String? =
        withContext(mainDispatcher) {
            when (val status = accessStatus()) {
                ALLOWED -> {
                    null
                }

                NOT_ALLOWED -> {
                    when {
                        permissionDenied -> PERMISSION_DENIED
                        !hasForegroundSurface() -> SURFACE_REQUIRED
                        else -> null
                    }
                }

                else -> {
                    status
                }
            }
        }

    suspend fun accessStatus(): String =
        try {
            ipc(bindTimeoutMillis) {
                when {
                    !bridge.pingBinder() -> if (bridge.isInstalled()) SERVER_STOPPED else NOT_INSTALLED
                    bridge.isPreV11() -> UPDATE_SHIZUKU
                    bridge.permissionGranted() -> ALLOWED
                    else -> NOT_ALLOWED
                }
            }
        } catch (error: ShizukuUnavailableException) {
            error.message ?: SERVER_STOPPED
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
            val previous = connection ?: newConnection()
            connection = null
            ipc(bindTimeoutMillis) { bridge.unbindUserService(previous, remove = true) }
            delay(HELPER_EXIT_MILLIS)
            requireService(interactive = true)
        }
    }

    suspend fun command(
        method: String,
        params: JsonObject,
        timeoutMillis: Long = TIMEOUT_MILLIS,
    ): String = withHelper { it.command(method, params.toString(), timeoutMillis) }

    internal suspend fun videoFrame(): ScreenFrame =
        withHelper { helper ->
            val size = IntArray(2)
            val bitmap = helper.videoFrame(size, TIMEOUT_MILLIS)
            ScreenFrame(bitmap, size[0], size[1])
        }

    internal inner class VirtualControl(
        private val leaseId: Long,
        private val allowSharedWake: Boolean = false,
    ) : ScreenTransport {
        @Volatile private var helper: IDeviceControl? = null
        private val appsReady = CompletableDeferred<Unit>()

        @Volatile var displayId: Int? = null
            private set

        suspend fun open() {
            val bound = withContext(mainDispatcher) { requireService(interactive = false) }
            helper = bound
            displayId =
                call(bound, VIRTUAL_TIMEOUT_MILLIS) {
                    bound.openVirtualDisplay(
                        leaseId,
                        VIRTUAL_WIDTH,
                        VIRTUAL_HEIGHT,
                        VIRTUAL_DENSITY_DPI,
                        allowSharedWake,
                        VIRTUAL_TIMEOUT_MILLIS,
                    )
                }
            check((displayId ?: 0) > 0) { "Android did not create a secondary display." }
            command(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME))
            withTimeoutOrNull(4_000L) { appsReady.await() }
                ?: throw ShizukuUnavailableException("The Apps screen did not open on Freefall’s virtual display.")
        }

        fun onAppsReady(id: Int) {
            if (id > 0 && displayId == id) appsReady.complete(Unit)
        }

        suspend fun close() {
            val bound = helper ?: return
            helper = null
            displayId = null
            ipc(1_000L) { bound.closeVirtualDisplay(leaseId) }
        }

        override suspend fun command(command: PortalCommand) {
            val bound = checkNotNull(helper) { "The virtual display is closed." }
            if (bound !== service) throw ShizukuUnavailableException(SERVER_STOPPED)
            val raw =
                call(bound, VIRTUAL_TIMEOUT_MILLIS) {
                    bound.virtualCommand(leaseId, command.method, command.params.toString(), VIRTUAL_TIMEOUT_MILLIS)
                }
            checkReply(raw)
        }

        suspend fun frame(): ScreenFrame {
            val bound = checkNotNull(helper) { "The virtual display is closed." }
            if (bound !== service) throw ShizukuUnavailableException(SERVER_STOPPED)
            return call(bound, VIRTUAL_TIMEOUT_MILLIS) {
                val size = IntArray(2)
                val meta = LongArray(4)
                val bitmap = bound.virtualVideoFrame(leaseId, size, meta, VIRTUAL_TIMEOUT_MILLIS)
                ScreenFrame(bitmap, size[0], size[1], FrameStamp(meta[0], meta[1], meta[2], meta[3]))
            }
        }

        override suspend fun screenshot(): ByteArray = error("Use frame() for virtual capture.")
    }

    // A synchronous Binder transaction may outlive its client. Detach the waiter on cancellation
    // and release any frame delivered after the deadline.
    private suspend fun <T : Any> ipc(
        timeout: Long,
        block: () -> T,
    ): T =
        withTimeoutOrNull(timeout) {
            suspendCancellableCoroutine { continuation ->
                ipcExecutor.execute {
                    if (!continuation.isActive) return@execute
                    try {
                        continuation.resume(block()) { _, value, _ -> (value as? ScreenFrame)?.close() }
                    } catch (error: Exception) {
                        continuation.resumeWithException(error)
                    }
                }
            }
        } ?: throw ShizukuUnavailableException(HELPER_TIMEOUT)

    private suspend fun <T : Any> withHelper(block: (IDeviceControl) -> T): T {
        val helper = withContext(mainDispatcher) { requireService(interactive = false) }
        return call(helper, TIMEOUT_MILLIS) { block(helper) }
    }

    private suspend fun <T : Any> call(
        helper: IDeviceControl,
        timeout: Long,
        block: () -> T,
    ): T =
        try {
            ipc(timeout + 500L, block)
        } catch (error: RemoteException) {
            withContext(mainDispatcher) {
                if (service === helper) service = null
            }
            throw ShizukuUnavailableException(SERVER_STOPPED).apply { initCause(error) }
        }

    private fun checkReply(raw: String) {
        val reply = Json.parseToJsonElement(raw).jsonObject
        if (reply["ok"]?.jsonPrimitive?.booleanOrNull != true) {
            throw PortalCommandFailure(reply["detail"]?.jsonPrimitive?.contentOrNull.orEmpty())
        }
    }

    fun asTransport(): ScreenTransport =
        object : ScreenTransport {
            override suspend fun command(command: PortalCommand) {
                val raw = command(command.method, command.params, TIMEOUT_MILLIS)
                checkReply(raw)
            }

            override suspend fun screenshot(): ByteArray {
                error("Use videoFrame() for Shizuku screen capture.")
            }
        }

    private suspend fun requireService(interactive: Boolean): IDeviceControl {
        val status = accessStatus()
        if (status != ALLOWED) {
            if (status != NOT_ALLOWED) throw ShizukuUnavailableException(status)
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
        val requested = newConnection()
        connection = requested
        try {
            ipc(bindTimeoutMillis) { bridge.bindUserService(requested) }
            return awaitBinding(binding)
        } catch (error: Exception) {
            if (connection === requested && service == null) {
                connection = null
                ipcExecutor.execute {
                    try {
                        bridge.unbindUserService(requested)
                    } catch (_: RuntimeException) {
                        // Shizuku may have died before the detach arrived.
                    }
                }
            }
            val failure = if (error is ShizukuUnavailableException) error else ShizukuUnavailableException(error.message ?: SERVER_STOPPED)
            binding.completeExceptionally(failure)
            if (error is CancellationException) throw error
            throw failure
        }
    }

    private suspend fun awaitBinding(binding: CompletableDeferred<IDeviceControl>): IDeviceControl =
        withTimeoutOrNull(bindTimeoutMillis) { binding.await() } ?: throw ShizukuUnavailableException(HELPER_TIMEOUT)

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
            ipc(bindTimeoutMillis) { bridge.requestPermission(PERMISSION_REQUEST_CODE) }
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
        private const val VIRTUAL_TIMEOUT_MILLIS = 5_000L
        private const val VIRTUAL_WIDTH = 720
        private const val VIRTUAL_HEIGHT = 1600
        private const val VIRTUAL_DENSITY_DPI = 320
    }
}
