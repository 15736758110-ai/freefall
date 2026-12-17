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
import android.util.Log
import androidx.annotation.RequiresApi
import io.github.colonelpanic8.freefall.skydive.ScreenFrame
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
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
    private var virtualDisplay: ShizukuVirtualDisplay? = null
    private var pendingVirtualRelease: ScheduledFuture<*>? = null
    private val reaper =
        Executors.newSingleThreadScheduledExecutor { runnable ->
            Thread(runnable, "freefall-device-control-idle").apply { isDaemon = true }
        }

    override fun destroy() {
        synchronized(this) {
            releaseVirtualDisplay()
            release()
        }
        exitProcess(0)
    }

    @Synchronized
    override fun command(
        method: String,
        params: String,
        timeoutMillis: Long,
    ): String =
        session(timeoutMillis) { automation ->
            ShizukuPrimitives.run(automation, method, controlJson.parseToJsonElement(params).jsonObject)
            buildJsonObject { put("ok", true) }
        }

    @Synchronized
    override fun videoFrame(
        screenSize: IntArray,
        timeoutMillis: Long,
    ): Bitmap =
        withAutomation(timeoutMillis) { automation ->
            val bitmap = automation.takeScreenshot() ?: error("The screen could not be captured")
            screenSize[0] = bitmap.width
            screenSize[1] = bitmap.height
            ScreenFrame.scaled(bitmap).bitmap
        }

    @Synchronized
    override fun openVirtualDisplay(
        width: Int,
        height: Int,
        densityDpi: Int,
        timeoutMillis: Long,
    ): Int {
        require(Process.myUid() == SHELL_UID) { "Device control must run as Android's shell user" }
        if (Build.VERSION.SDK_INT < 33) throw IllegalArgumentException("Virtual display mode requires Android 13 or later.")
        require(timeoutMillis in 1..MAX_TIMEOUT_MILLIS) { "Invalid timeout" }
        pendingVirtualRelease?.cancel(false)
        val identity = Binder.clearCallingIdentity()
        return try {
            releaseVirtualDisplay()
            val created = ShizukuVirtualDisplay.open(width, height, densityDpi)
            virtualDisplay = created
            scheduleVirtualRelease()
            created.displayId
        } finally {
            Binder.restoreCallingIdentity(identity)
        }
    }

    @Synchronized
    override fun closeVirtualDisplay() {
        val identity = Binder.clearCallingIdentity()
        try {
            releaseVirtualDisplay()
        } finally {
            Binder.restoreCallingIdentity(identity)
        }
    }

    @Synchronized
    override fun virtualCommand(
        method: String,
        params: String,
        timeoutMillis: Long,
    ): String =
        try {
            if (Build.VERSION.SDK_INT < 33) throw IllegalArgumentException("Virtual display mode requires Android 13 or later.")
            withVirtualDisplay(timeoutMillis) { display ->
                display.runCommand(method, controlJson.parseToJsonElement(params).jsonObject)
                buildJsonObject { put("ok", true) }
            }
        } catch (error: Exception) {
            buildJsonObject {
                put("ok", false)
                put("reason", "error")
                put("detail", "${error.javaClass.simpleName}: ${error.message.orEmpty()}".take(MAX_DETAIL_CHARS))
            }
        }.toString()

    @Synchronized
    override fun virtualVideoFrame(
        screenSize: IntArray,
        timeoutMillis: Long,
    ): Bitmap {
        if (Build.VERSION.SDK_INT < 33) throw IllegalArgumentException("Virtual display mode requires Android 13 or later.")
        return withVirtualDisplay(timeoutMillis) { display ->
            val bitmap = display.captureFrame(timeoutMillis)
            screenSize[0] = bitmap.width
            screenSize[1] = bitmap.height
            ScreenFrame.scaled(bitmap).bitmap
        }
    }

    private fun <T> withVirtualDisplay(
        timeoutMillis: Long,
        block: (ShizukuVirtualDisplay) -> T,
    ): T {
        require(Process.myUid() == SHELL_UID) { "Device control must run as Android's shell user" }
        if (Build.VERSION.SDK_INT < 33) throw IllegalArgumentException("Virtual display mode requires Android 13 or later.")
        require(timeoutMillis in 1..MAX_TIMEOUT_MILLIS) { "Invalid timeout" }
        pendingVirtualRelease?.cancel(false)
        val identity = Binder.clearCallingIdentity()
        try {
            val active = virtualDisplay ?: error("No virtual display is active")
            return block(active)
        } finally {
            Binder.restoreCallingIdentity(identity)
            if (virtualDisplay != null) scheduleVirtualRelease()
        }
    }

    private fun scheduleVirtualRelease() {
        pendingVirtualRelease?.cancel(false)
        pendingVirtualRelease =
            reaper.schedule({ synchronized(this) { releaseVirtualDisplay() } }, VIRTUAL_IDLE_MILLIS, TimeUnit.MILLISECONDS)
    }

    private fun releaseVirtualDisplay() {
        pendingVirtualRelease?.cancel(false)
        pendingVirtualRelease = null
        val current = virtualDisplay ?: return
        virtualDisplay = null
        if (Build.VERSION.SDK_INT >= 33) {
            runCatching { current.close() }
                .onFailure { Log.w(TAG, "Virtual display did not close cleanly", it) }
        }
    }

    private fun session(
        timeoutMillis: Long,
        block: (UiAutomation) -> JsonObject,
    ): String =
        try {
            withAutomation(timeoutMillis, block)
        } catch (error: Exception) {
            buildJsonObject {
                put("ok", false)
                put("reason", "error")
                put("detail", "${error.javaClass.simpleName}: ${error.message.orEmpty()}".take(MAX_DETAIL_CHARS))
            }
        }.toString()

    private fun <T> withAutomation(
        timeoutMillis: Long,
        block: (UiAutomation) -> T,
    ): T {
        require(Process.myUid() == SHELL_UID) { "Device control must run as Android's shell user" }
        require(timeoutMillis in 1..MAX_TIMEOUT_MILLIS) { "Invalid timeout" }
        pendingRelease?.cancel(false)
        val identity = Binder.clearCallingIdentity()
        try {
            val current = connection ?: open().also { connection = it }
            return block(current.automation)
        } catch (error: Exception) {
            if (error !is ShizukuPrimitives.Failure) release()
            throw error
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
        const val VIRTUAL_IDLE_MILLIS = 60_000L
        const val FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 0x1
    }
}

private val controlJson = Json { ignoreUnknownKeys = true }
