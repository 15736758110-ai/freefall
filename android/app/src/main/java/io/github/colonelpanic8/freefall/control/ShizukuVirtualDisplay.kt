package io.github.colonelpanic8.freefall.control

import android.annotation.SuppressLint
import android.content.AttributionSource
import android.content.Context
import android.content.ContextWrapper
import android.graphics.Bitmap
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.hardware.display.VirtualDisplayConfig
import android.media.Image
import android.media.ImageReader
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.view.Display
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import androidx.annotation.RequiresApi
import androidx.core.graphics.createBitmap
import dalvik.system.PathClassLoader
import kotlinx.serialization.json.JsonObject
import java.lang.reflect.InvocationTargetException

/**
 * Manages a headless offscreen [VirtualDisplay] owned by `com.android.shell` (UID 2000) inside the
 * Shizuku user service. Captures frames through an [ImageReader] and routes input events directly
 * to that display's `displayId` via `InputManagerGlobal`.
 */
@RequiresApi(33)
@SuppressLint("PrivateApi", "DiscouragedPrivateApi", "BlockedPrivateApi", "SoonBlockedPrivateApi")
internal class ShizukuVirtualDisplay private constructor(
    val width: Int,
    val height: Int,
    private val readerThread: HandlerThread,
    private val reader: ImageReader,
    private val virtualDisplay: VirtualDisplay,
    private val frameLock: Any,
    private val frameState: FrameState,
    private val inputManager: Any,
    private val powerManager: Any?,
) {
    private class FrameState {
        var latestBitmap: Bitmap? = null
        var lastCopyMs: Long = 0L
        var frameCount: Long = 0L
    }

    val displayId: Int = virtualDisplay.display.displayId
    private val injector = DisplayInputInjector(displayId, inputManager)
    private var cutPhysicalPower = false
    private var closed = false

    fun prime() {
        ensureAwake()
        injector.sendKeyCode(KeyEvent.KEYCODE_HOME)
    }

    fun captureFrame(timeoutMillis: Long): Bitmap {
        check(!closed) { "Virtual display is closed" }
        ensureAwake()
        val deadline = SystemClock.uptimeMillis() + timeoutMillis.coerceAtMost(FIRST_FRAME_TIMEOUT_MILLIS)
        var nudgedHome = false
        synchronized(frameLock) {
            while (frameState.latestBitmap == null) {
                val remaining = deadline - SystemClock.uptimeMillis()
                if (remaining <= 0) break
                if (!nudgedHome && remaining < FIRST_FRAME_TIMEOUT_MILLIS - HOME_NUDGE_DELAY_MILLIS) {
                    nudgedHome = true
                    runCatching { injector.sendKeyCode(KeyEvent.KEYCODE_HOME) }
                }
                @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
                (frameLock as Object).wait(remaining.coerceAtMost(200L))
            }
            val current = frameState.latestBitmap ?: error("The virtual display produced no frames.")
            return checkNotNull(current.copy(Bitmap.Config.ARGB_8888, false)) {
                "Could not copy virtual display frame."
            }
        }
    }

    fun runCommand(
        method: String,
        params: JsonObject,
    ) {
        check(!closed) { "Virtual display is closed" }
        ensureAwake()
        ShizukuPrimitives.run(injector, method, params)
    }

    fun close() {
        if (closed) return
        closed = true
        val shouldSleep = cutPhysicalPower
        cutPhysicalPower = false
        runCatching { virtualDisplay.release() }
        runCatching { reader.close() }
        synchronized(frameLock) {
            frameState.latestBitmap?.recycle()
            frameState.latestBitmap = null
        }
        runCatching { readerThread.quitSafely() }
        if (shouldSleep && isKeyguardLocked() != false) {
            runCatching { sleepDefaultDisplay(powerManager) }
                .onFailure { Log.w(TAG, "Could not return physical display to sleep", it) }
        }
    }

    private fun ensureAwake() {
        val interactive = isDisplayInteractive(powerManager, displayId, virtualDisplay.display)
        if (interactive) return
        wakeDisplay(powerManager, displayId)
        if (setPhysicalDisplayPowerMode(POWER_MODE_OFF)) {
            cutPhysicalPower = true
        }
    }

    private class ShellContext : ContextWrapper(null) {
        override fun getPackageName(): String = SHELL_PACKAGE

        override fun getOpPackageName(): String = SHELL_PACKAGE

        override fun getApplicationContext(): Context = this

        override fun getAttributionSource(): AttributionSource =
            AttributionSource
                .Builder(Process.myUid())
                .setPackageName(SHELL_PACKAGE)
                .build()
    }

    private class DisplayInputInjector(
        private val displayId: Int,
        private val inputManager: Any,
    ) : ShizukuPrimitives.InputInjector {
        private val setDisplayIdMethod = InputEvent::class.java.getMethod("setDisplayId", Int::class.javaPrimitiveType)
        private val injectMethod =
            inputManager.javaClass.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)

        override fun injectMotion(event: MotionEvent): Boolean = inject(event)

        override fun injectKey(event: KeyEvent): Boolean = inject(event)

        override fun performGlobal(action: Int): Boolean =
            when (action) {
                1 -> sendKeyCode(KeyEvent.KEYCODE_BACK)
                2 -> sendKeyCode(KeyEvent.KEYCODE_HOME)
                4, 8 -> launchVirtualNotifications(displayId) || sendKeyCode(KeyEvent.KEYCODE_NOTIFICATION)
                else -> false
            }

        override fun replaceFocusedText(text: String): Boolean = false

        fun sendKeyCode(keyCode: Int): Boolean {
            val now = SystemClock.uptimeMillis()
            val down =
                KeyEvent(
                    now,
                    now,
                    KeyEvent.ACTION_DOWN,
                    keyCode,
                    0,
                    0,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0,
                    0,
                    InputDevice.SOURCE_KEYBOARD,
                )
            val up =
                KeyEvent(
                    now,
                    SystemClock.uptimeMillis(),
                    KeyEvent.ACTION_UP,
                    keyCode,
                    0,
                    0,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0,
                    0,
                    InputDevice.SOURCE_KEYBOARD,
                )
            return inject(down) && inject(up)
        }

        private fun inject(event: InputEvent): Boolean =
            try {
                setDisplayIdMethod.invoke(event, displayId)
                injectMethod.invoke(inputManager, event, INJECT_MODE_WAIT_FOR_FINISH) as Boolean
            } catch (error: InvocationTargetException) {
                throw error.targetException
            }
    }

    companion object {
        private const val TAG = "FreefallVirtualDisplay"
        private const val SHELL_PACKAGE = "com.android.shell"
        private const val FREEFALL_RELEASE_PACKAGE = "io.github.colonelpanic8.freefall"
        private const val FREEFALL_DEBUG_PACKAGE = "io.github.colonelpanic8.freefall.debug"
        private const val NOTIFICATIONS_ACTIVITY = "io.github.colonelpanic8.freefall.notifications.VirtualNotificationsActivity"
        private const val INJECT_MODE_WAIT_FOR_FINISH = 2
        private const val POWER_MODE_OFF = 0
        private const val MIN_COPY_INTERVAL_MS = 80L
        private const val FIRST_FRAME_TIMEOUT_MILLIS = 4_000L
        private const val HOME_NUDGE_DELAY_MILLIS = 600L

        private val VIRTUAL_DISPLAY_FLAG_NAMES =
            listOf(
                "VIRTUAL_DISPLAY_FLAG_PUBLIC",
                "VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY",
                "VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH",
                "VIRTUAL_DISPLAY_FLAG_ROTATES_WITH_CONTENT",
                "VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL",
                "VIRTUAL_DISPLAY_FLAG_SHOULD_SHOW_SYSTEM_DECORATIONS",
                "VIRTUAL_DISPLAY_FLAG_TRUSTED",
                "VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP",
                "VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED",
                "VIRTUAL_DISPLAY_FLAG_TOUCH_FEEDBACK_DISABLED",
            )

        fun open(
            width: Int,
            height: Int,
            densityDpi: Int,
        ): ShizukuVirtualDisplay {
            require(width in 320..2400 && height in 320..2400) { "Invalid virtual display dimensions" }
            require(densityDpi in 120..640) { "Invalid virtual display density" }

            val frameLock = Any()
            val frameState = FrameState()
            val readerThread = HandlerThread("freefall-virtual-display").apply { start() }
            val readerHandler = Handler(readerThread.looper)
            val reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3)

            reader.setOnImageAvailableListener({ availableReader ->
                val image = availableReader.acquireLatestImage() ?: return@setOnImageAvailableListener
                try {
                    val now = SystemClock.uptimeMillis()
                    synchronized(frameLock) {
                        frameState.frameCount++
                        if (frameState.latestBitmap == null || now - frameState.lastCopyMs >= MIN_COPY_INTERVAL_MS) {
                            val bitmap = imageToBitmap(image, width, height)
                            frameState.latestBitmap?.recycle()
                            frameState.latestBitmap = bitmap
                            frameState.lastCopyMs = now
                            @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
                            (frameLock as Object).notifyAll()
                        }
                    }
                } catch (error: Throwable) {
                    Log.w(TAG, "Failed to copy virtual display frame", error)
                } finally {
                    image.close()
                }
            }, readerHandler)

            return try {
                val flags = collectFlags()
                val virtualDisplay = createVirtualDisplay(width, height, densityDpi, reader.surface, flags)
                val inputManager = obtainInputManager()
                val powerManager = runCatching { obtainPowerManager() }.getOrNull()
                ShizukuVirtualDisplay(
                    width = width,
                    height = height,
                    readerThread = readerThread,
                    reader = reader,
                    virtualDisplay = virtualDisplay,
                    frameLock = frameLock,
                    frameState = frameState,
                    inputManager = inputManager,
                    powerManager = powerManager,
                ).apply { prime() }
            } catch (error: Throwable) {
                runCatching { reader.close() }
                synchronized(frameLock) {
                    frameState.latestBitmap?.recycle()
                    frameState.latestBitmap = null
                }
                runCatching { readerThread.quitSafely() }
                if (error is SecurityException) {
                    throw IllegalStateException(
                        "This Android build does not allow Shizuku to create an unlocked virtual display.",
                        error,
                    )
                }
                throw error
            }
        }

        private fun collectFlags(): Int {
            var combined = 0
            for (name in VIRTUAL_DISPLAY_FLAG_NAMES) {
                runCatching {
                    val field = DisplayManager::class.java.getDeclaredField(name)
                    field.isAccessible = true
                    combined = combined or field.getInt(null)
                }
            }
            return combined
        }

        private fun createVirtualDisplay(
            width: Int,
            height: Int,
            densityDpi: Int,
            surface: Surface,
            flags: Int,
        ): VirtualDisplay {
            val context = ShellContext()
            val ctor = DisplayManager::class.java.getDeclaredConstructor(Context::class.java)
            ctor.isAccessible = true
            val dm = ctor.newInstance(context)
            return try {
                if (Build.VERSION.SDK_INT >= 34) {
                    val config =
                        VirtualDisplayConfig
                            .Builder("freefall-virtual", width, height, densityDpi)
                            .setSurface(surface)
                            .setFlags(flags)
                            .build()
                    checkNotNull(dm.createVirtualDisplay(config, null, null)) {
                        "Android refused to create a virtual display."
                    }
                } else {
                    @Suppress("DEPRECATION")
                    checkNotNull(dm.createVirtualDisplay("freefall-virtual", width, height, densityDpi, surface, flags)) {
                        "Android refused to create a virtual display."
                    }
                }
            } catch (error: InvocationTargetException) {
                throw error.targetException
            }
        }

        private fun obtainInputManager(): Any =
            try {
                Class.forName("android.hardware.input.InputManagerGlobal").getMethod("getInstance").invoke(null)!!
            } catch (_: Throwable) {
                Class.forName("android.hardware.input.InputManager").getMethod("getInstance").invoke(null)!!
            }

        private fun obtainPowerManager(): Any {
            val serviceManager = Class.forName("android.os.ServiceManager")
            val binder = serviceManager.getMethod("getService", String::class.java).invoke(null, "power") as IBinder
            val stub = Class.forName("android.os.IPowerManager\$Stub")
            return stub.getMethod("asInterface", IBinder::class.java).invoke(null, binder)!!
        }

        private fun isKeyguardLocked(): Boolean? =
            runCatching {
                val serviceManager = Class.forName("android.os.ServiceManager")
                val binder = serviceManager.getMethod("getService", String::class.java).invoke(null, "window") as IBinder
                val stub = Class.forName("android.view.IWindowManager\$Stub")
                val windowManager = stub.getMethod("asInterface", IBinder::class.java).invoke(null, binder)!!
                windowManager.javaClass.getMethod("isKeyguardLocked").invoke(windowManager) as Boolean
            }.getOrNull()

        private fun isDisplayInteractive(
            powerManager: Any?,
            displayId: Int,
            display: Display,
        ): Boolean {
            if (powerManager != null) {
                val interactive =
                    runCatching {
                        powerManager
                            .javaClass
                            .getMethod("isDisplayInteractive", Int::class.javaPrimitiveType)
                            .invoke(powerManager, displayId) as Boolean
                    }.getOrNull()
                if (interactive != null) return interactive
            }
            return display.state == Display.STATE_ON
        }

        private fun wakeDisplay(
            powerManager: Any?,
            displayId: Int,
        ) {
            if (powerManager == null) return
            val now = SystemClock.uptimeMillis()
            val woken =
                runCatching {
                    powerManager
                        .javaClass
                        .getMethod(
                            "wakeUpWithDisplayId",
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            String::class.java,
                            String::class.java,
                            Int::class.javaPrimitiveType,
                        ).invoke(powerManager, now, 0, "freefall-virtual", SHELL_PACKAGE, displayId)
                    true
                }.getOrDefault(false)
            if (!woken) {
                runCatching {
                    powerManager
                        .javaClass
                        .getMethod(
                            "wakeUp",
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            String::class.java,
                            String::class.java,
                        ).invoke(powerManager, now, 0, "freefall-virtual", SHELL_PACKAGE)
                }
            }
        }

        private fun sleepDefaultDisplay(powerManager: Any?) {
            if (powerManager == null) return
            val now = SystemClock.uptimeMillis()
            val slept =
                runCatching {
                    powerManager
                        .javaClass
                        .getMethod(
                            "goToSleepWithDisplayId",
                            Int::class.javaPrimitiveType,
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                        ).invoke(powerManager, Display.DEFAULT_DISPLAY, now, 0, 0)
                    true
                }.getOrDefault(false)
            if (!slept) {
                runCatching {
                    powerManager
                        .javaClass
                        .getMethod(
                            "goToSleep",
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                        ).invoke(powerManager, now, 0, 0)
                }
            }
        }

        private fun setPhysicalDisplayPowerMode(mode: Int): Boolean =
            runCatching {
                val cl = PathClassLoader("/system/framework/services.jar", ClassLoader.getSystemClassLoader())
                val dc = cl.loadClass("com.android.server.display.DisplayControl")
                val loadLib = Runtime::class.java.getDeclaredMethod("loadLibrary0", Class::class.java, String::class.java)
                loadLib.isAccessible = true
                loadLib.invoke(Runtime.getRuntime(), dc, "android_servers")
                val ids = dc.getMethod("getPhysicalDisplayIds").invoke(null) as LongArray
                if (ids.isEmpty()) return false
                val getToken = dc.getMethod("getPhysicalDisplayToken", Long::class.javaPrimitiveType)
                val sc = Class.forName("android.view.SurfaceControl")
                val setMode = sc.getMethod("setDisplayPowerMode", IBinder::class.java, Int::class.javaPrimitiveType)
                var changed = false
                for (id in ids) {
                    val token = runCatching { getToken.invoke(null, id) as? IBinder }.getOrNull() ?: continue
                    runCatching {
                        setMode.invoke(null, token, mode)
                        changed = true
                    }
                }
                changed
            }.onFailure {
                Log.w(TAG, "Could not set physical display power mode=$mode", it)
            }.getOrDefault(false)

        private fun launchVirtualNotifications(displayId: Int): Boolean {
            val loaderDesc =
                ShizukuVirtualDisplay::class.java.classLoader
                    ?.toString()
                    .orEmpty()
            val pkg =
                if (loaderDesc.contains(FREEFALL_DEBUG_PACKAGE)) {
                    FREEFALL_DEBUG_PACKAGE
                } else {
                    FREEFALL_RELEASE_PACKAGE
                }
            return runCatching {
                val process =
                    ProcessBuilder(
                        "am",
                        "start",
                        "--display",
                        displayId.toString(),
                        "-n",
                        "$pkg/$NOTIFICATIONS_ACTIVITY",
                    ).redirectErrorStream(true).start()
                val output = process.inputStream.bufferedReader().readText()
                val ok = process.waitFor() == 0 && !output.contains("Error:")
                if (!ok) Log.w(TAG, "am start notifications failed: $output")
                ok
            }.onFailure {
                Log.w(TAG, "Could not launch VirtualNotificationsActivity on display $displayId", it)
            }.getOrDefault(false)
        }

        private fun imageToBitmap(
            image: Image,
            width: Int,
            height: Int,
        ): Bitmap {
            val plane = image.planes[0]
            val buffer = plane.buffer
            val pixelStride = plane.pixelStride
            val rowStride = plane.rowStride
            val rowPadding = rowStride - pixelStride * width
            val padded = createBitmap(width + rowPadding / pixelStride, height)
            padded.copyPixelsFromBuffer(buffer)
            if (rowPadding == 0) return padded
            val cropped = Bitmap.createBitmap(padded, 0, 0, width, height)
            padded.recycle()
            return cropped
        }
    }
}
