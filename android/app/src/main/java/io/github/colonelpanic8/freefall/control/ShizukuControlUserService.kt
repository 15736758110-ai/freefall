package io.github.colonelpanic8.freefall.control

import android.accessibilityservice.AccessibilityServiceInfo
import android.annotation.SuppressLint
import android.app.UiAutomation
import android.graphics.Bitmap
import android.os.Binder
import android.os.Build
import android.os.HandlerThread
import android.os.Looper
import android.os.Process
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresApi
import io.github.colonelpanic8.freefall.skydive.ScreenFrame
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import kotlin.system.exitProcess

/**
 * Runs inside the Shizuku user service as shell (UID 2000). Accepts only fixed input primitives
 * and scaled screenshot capture for Skydive video streaming.
 */
@RequiresApi(30)
@SuppressLint("PrivateApi", "DiscouragedPrivateApi")
class ShizukuControlUserService : IDeviceControl.Stub() {
    private class Connection(
        val thread: HandlerThread,
        val automation: UiAutomation,
    )

    private var connection: Connection? = null
    private var pendingRelease: ScheduledFuture<*>? = null
    private val virtual = VirtualDisplayLease<ShizukuVirtualDisplay>(SystemClock::elapsedRealtime)
    private val operations = ThreadPoolExecutor(0, 4, 20, TimeUnit.SECONDS, SynchronousQueue())
    private val reaper =
        Executors.newSingleThreadScheduledExecutor { runnable ->
            Thread(runnable, "freefall-device-control-idle").apply { isDaemon = true }
        }

    init {
        if (Build.VERSION.SDK_INT >= 33) {
            reaper.scheduleWithFixedDelay({ virtual.expire()?.close() }, 10, 10, TimeUnit.SECONDS)
        }
    }

    override fun destroy() {
        if (Build.VERSION.SDK_INT >= 33) virtual.retire(Long.MAX_VALUE)?.close()
        exitProcess(0)
    }

    @Synchronized
    override fun command(
        method: String,
        params: String,
        timeoutMillis: Long,
    ): String =
        session(method, params, timeoutMillis) { automation, parsed ->
            ShizukuPrimitives.run(automation, method, parsed)
        }

    @Synchronized
    override fun videoFrame(
        screenSize: IntArray,
        timeoutMillis: Long,
    ): Bitmap =
        withAutomation(
            timeoutMillis = timeoutMillis,
            operation = "videoFrame",
            canRetry = { it !is IllegalArgumentException },
        ) { automation ->
            val bitmap = automation.takeScreenshot() ?: error("The screen could not be captured")
            screenSize[0] = bitmap.width
            screenSize[1] = bitmap.height
            ScreenFrame.scaled(bitmap).bitmap
        }

    override fun openVirtualDisplay(
        leaseId: Long,
        width: Int,
        height: Int,
        densityDpi: Int,
        allowSharedWake: Boolean,
        timeoutMillis: Long,
    ): Int {
        if (Build.VERSION.SDK_INT < 33) error("Virtual display mode requires Android 13 or later.")
        try {
            return virtualOperation(timeoutMillis) {
                virtual.begin(leaseId)?.close()
                val created = ShizukuVirtualDisplay.open(width, height, densityDpi, allowSharedWake)
                if (!virtual.attach(leaseId, created)) {
                    created.close()
                    error("Virtual display startup cancelled")
                }
                created.displayId
            }
        } catch (error: Exception) {
            closeVirtualDisplay(leaseId)
            throw error
        }
    }

    override fun closeVirtualDisplay(leaseId: Long) {
        if (Build.VERSION.SDK_INT < 33) return
        val identity = Binder.clearCallingIdentity()
        try {
            virtual.retire(leaseId)?.close()
        } finally {
            Binder.restoreCallingIdentity(identity)
        }
    }

    override fun virtualCommand(
        leaseId: Long,
        method: String,
        params: String,
        timeoutMillis: Long,
    ): String {
        if (Build.VERSION.SDK_INT < 33) error("Virtual display mode requires Android 13 or later.")
        return virtualOperation(timeoutMillis) {
            try {
                virtual.acquire(leaseId).runCommand(method, controlJson.parseToJsonElement(params).jsonObject)
                buildJsonObject { put("ok", true) }
            } catch (error: ShizukuPrimitives.Failure) {
                Log.w(
                    TAG,
                    "Virtual command $method failed (dispatched=${error.dispatched}, recoverable=${error.recoverable}): ${error.message}",
                )
                encodeCommandFailure(error, MAX_DETAIL_CHARS)
            }.toString()
        }
    }

    override fun virtualVideoFrame(
        leaseId: Long,
        screenSize: IntArray,
        metadata: LongArray,
        timeoutMillis: Long,
    ): Bitmap {
        if (Build.VERSION.SDK_INT < 33) error("Virtual display mode requires Android 13 or later.")
        return virtualOperation(timeoutMillis) {
            val bitmap = virtual.acquire(leaseId).captureFrame(timeoutMillis, metadata)
            screenSize[0] = bitmap.width
            screenSize[1] = bitmap.height
            ScreenFrame.scaled(bitmap).bitmap
        }
    }

    // A stuck framework call must leave the lease lock and a Binder thread available for close.
    private fun <T> virtualOperation(
        timeoutMillis: Long,
        block: () -> T,
    ): T {
        require(Process.myUid() == SHELL_UID) { "Device control must run as Android's shell user" }
        require(timeoutMillis in 1..MAX_TIMEOUT_MILLIS) { "Invalid timeout" }
        val task = operations.submit<T> { block() }
        return try {
            task.get(timeoutMillis, TimeUnit.MILLISECONDS)
        } catch (error: ExecutionException) {
            throw IllegalStateException(error.cause?.message ?: "Virtual display operation failed", error.cause)
        } catch (error: TimeoutException) {
            task.cancel(true)
            throw IllegalStateException("Virtual display operation timed out.", error)
        } catch (error: InterruptedException) {
            task.cancel(true)
            throw IllegalStateException("Virtual display operation cancelled.", error)
        }
    }

    private fun session(
        method: String,
        params: String,
        timeoutMillis: Long,
        block: (UiAutomation, JsonObject) -> Unit,
    ): String =
        try {
            val parsed =
                try {
                    controlJson.parseToJsonElement(params).jsonObject
                } catch (error: Exception) {
                    throw IllegalArgumentException(error.message ?: "Invalid command parameters", error)
                }
            var repaired = false
            withAutomation(
                timeoutMillis = timeoutMillis,
                operation = method,
                canRetry = ::canRetryCommandAfterReconnect,
                onRepaired = { repaired = true },
            ) { automation ->
                block(automation, parsed)
            }
            buildJsonObject {
                put("ok", true)
                if (repaired) put("repaired", true)
            }
        } catch (error: Exception) {
            val encoded = encodeCommandFailure(error, MAX_DETAIL_CHARS)
            Log.w(TAG, "Command $method failed (${error.javaClass.simpleName}): $encoded")
            encoded
        }.toString()

    private fun <T> withAutomation(
        timeoutMillis: Long,
        operation: String,
        canRetry: (Exception) -> Boolean,
        onRepaired: () -> Unit = {},
        block: (UiAutomation) -> T,
    ): T {
        require(Process.myUid() == SHELL_UID) { "Device control must run as Android's shell user" }
        require(timeoutMillis in 1..MAX_TIMEOUT_MILLIS) { "Invalid timeout" }
        pendingRelease?.cancel(false)
        val identity = Binder.clearCallingIdentity()
        try {
            var attempt = 0
            while (true) {
                val current = connection ?: open().also { connection = it }
                try {
                    return block(current.automation).also {
                        if (attempt > 0) {
                            Log.i(TAG, "Recovered $operation after UiAutomation reconnect")
                            onRepaired()
                        }
                    }
                } catch (error: Exception) {
                    if (shouldReleaseAutomation(error)) release()
                    if (attempt == 0 && canRetry(error)) {
                        attempt++
                        Log.w(TAG, "Retrying $operation after UiAutomation reconnect (${error.javaClass.simpleName}: ${error.message})")
                        continue
                    }
                    throw error
                }
            }
        } finally {
            Binder.restoreCallingIdentity(identity)
            pendingRelease = reaper.schedule({ synchronized(this) { release() } }, IDLE_MILLIS, TimeUnit.MILLISECONDS)
        }
    }

    private fun open(): Connection {
        val thread = HandlerThread("freefall-device-control")
        thread.start()
        return try {
            Connection(thread, connect(thread.looper))
        } catch (error: Exception) {
            thread.quitSafely()
            throw error
        }
    }

    private fun release() {
        val current = connection ?: return
        connection = null
        runCatching { UiAutomation::class.java.getMethod("disconnect").invoke(current.automation) }
            .onFailure { Log.w(TAG, "UiAutomation did not disconnect", it) }
        current.thread.quitSafely()
    }

    private fun connect(looper: Looper): UiAutomation {
        val connectionType = Class.forName("android.app.IUiAutomationConnection")
        val connection = Class.forName("android.app.UiAutomationConnection").getConstructor().newInstance()
        val automation =
            UiAutomation::class.java
                .getConstructor(Looper::class.java, connectionType)
                .newInstance(looper, connection)
        try {
            UiAutomation::class.java
                .getMethod("connect", Int::class.javaPrimitiveType)
                .invoke(automation, FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES)
        } catch (error: InvocationTargetException) {
            throw error.targetException
        }
        automation.serviceInfo =
            automation.serviceInfo.apply {
                flags = flags or AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS or
                    AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
            }
        return automation
    }

    private companion object {
        const val TAG = "FreefallDeviceControl"
        const val SHELL_UID = 2000
        const val MAX_TIMEOUT_MILLIS = 30_000L
        const val MAX_DETAIL_CHARS = 300
        const val IDLE_MILLIS = 20_000L
        const val FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 0x1
    }
}

private val controlJson = Json { ignoreUnknownKeys = true }

private fun isInvalidCommandError(error: Exception): Boolean =
    error is IllegalArgumentException || error is NoSuchElementException || error is SerializationException

internal fun shouldReleaseAutomation(error: Exception): Boolean =
    when {
        error is ShizukuPrimitives.Failure -> error.recoverable
        isInvalidCommandError(error) -> false
        else -> true
    }

internal fun canRetryCommandAfterReconnect(error: Exception): Boolean =
    when {
        error is ShizukuPrimitives.Failure -> !error.dispatched && error.recoverable
        isInvalidCommandError(error) -> false
        else -> true
    }

internal fun encodeCommandFailure(
    error: Exception,
    maxDetailChars: Int = 300,
): JsonObject {
    val dispatched = (error as? ShizukuPrimitives.Failure)?.dispatched ?: false
    val recoverable =
        when {
            error is ShizukuPrimitives.Failure -> error.recoverable
            isInvalidCommandError(error) -> false
            else -> true
        }
    val detail =
        error.message
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?: error.javaClass.simpleName
    return buildJsonObject {
        put("ok", false)
        put("reason", "error")
        put("detail", detail.take(maxDetailChars))
        put("dispatched", dispatched)
        put("recoverable", recoverable)
    }
}
