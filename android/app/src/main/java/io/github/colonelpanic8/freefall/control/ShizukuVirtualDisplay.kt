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
import kotlinx.serialization.json.JsonObject
import java.io.File
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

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
    private val virtualDisplay: VirtualDisplay,
    private val frameState: FrameState,
    private val inputManager: Any,
    private val powerManager: Any?,
) {
    private class FrameState {
        @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
        val lock = Object()
        private var source: ImageReader? = null
        private var redrawFor = 0L
        var image: Image? = null
        var sequence = 0L
        var lastInputSequence = 0L
        var lastInputNanos = 0L
        var closed = false

        fun newSurface(
            width: Int,
            height: Int,
            thread: HandlerThread,
        ): Surface =
            synchronized(lock) {
                check(!closed)
                image?.close()
                image = null
                source?.close()
                val reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3)
                source = reader
                reader.setOnImageAvailableListener(::accept, Handler(thread.looper))
                reader.surface
            }

        // A no-op gesture can leave a static surface with no subsequent buffer. Request one
        // new composition without ever treating a cached frame as post-input.
        fun needsRedraw(): Boolean =
            synchronized(lock) {
                val barrier = lastInputNanos
                if (closed || barrier == 0L || redrawFor == barrier || System.nanoTime() - barrier < 350_000_000L) return false
                if (sequence > lastInputSequence && (image?.timestamp ?: 0L) > barrier) return false
                redrawFor = barrier
                true
            }

        private fun accept(reader: ImageReader) {
            synchronized(lock) {
                if (closed || reader !== source) return
                val latest = reader.acquireLatestImage() ?: return
                image?.close()
                image = latest
                sequence++
                lock.notifyAll()
            }
        }

        fun close() {
            synchronized(lock) {
                closed = true
                image?.close()
                image = null
                source?.close()
                source = null
                lock.notifyAll()
            }
        }
    }

    val displayId: Int = virtualDisplay.display.displayId
    private val closed = AtomicBoolean()
    private val injector = DisplayInputInjector(displayId, inputManager, closed)

    private var sharedPowerGroup = true

    private fun prime(allowSharedWake: Boolean) {
        val infoType = Class.forName("android.view.DisplayInfo")
        val info = infoType.getDeclaredConstructor().newInstance()
        val valid = Display::class.java.getMethod("getDisplayInfo", infoType).invoke(virtualDisplay.display, info) as Boolean
        val group = infoType.getField("displayGroupId").getInt(info)
        check(valid && displayId > Display.DEFAULT_DISPLAY && group >= 0) { "Android did not create a valid virtual display." }
        // Android 17 can put an OWN_DISPLAY_GROUP display in group 0.
        sharedPowerGroup = group == 0
        val unlocked = Display::class.java.getField("FLAG_ALWAYS_UNLOCKED").getInt(null)
        check(virtualDisplay.display.flags and unlocked != 0) { "Android refused an unlocked virtual display." }
        ensureAwake(allowSharedWake)
        Log.i(TAG, "Virtual display ready id=$displayId group=$group")
    }

    fun captureFrame(
        timeoutMillis: Long,
        metadata: LongArray,
    ): Bitmap {
        ensureAwake()
        val started = SystemClock.uptimeMillis()
        val deadline = started + timeoutMillis.coerceAtMost(FIRST_FRAME_TIMEOUT_MILLIS)
        if (frameState.needsRedraw()) virtualDisplay.surface = frameState.newSurface(width, height, readerThread)
        synchronized(frameState.lock) {
            while (!frameState.closed) {
                val firstBuffer = frameState.sequence == 1L && frameState.image != null
                if (frameState.image != null && !firstBuffer) break
                val limit = if (firstBuffer) minOf(deadline, started + 300L) else deadline
                val remaining = limit - SystemClock.uptimeMillis()
                if (remaining <= 0) break
                frameState.lock.wait(remaining)
            }
            val image = checkNotNull(frameState.image) { "The virtual display produced no frames." }
            metadata[0] = frameState.sequence
            metadata[1] = image.timestamp
            metadata[2] = frameState.lastInputSequence
            metadata[3] = frameState.lastInputNanos
            return imageToBitmap(image, width, height)
        }
    }

    @Synchronized
    fun runCommand(
        method: String,
        params: JsonObject,
    ) {
        ensureAwake()
        try {
            ShizukuPrimitives.run(injector, method, params)
        } catch (error: ShizukuPrimitives.Failure) {
            if (error.dispatched || !error.recoverable) throw error
            Log.w(TAG, "Retrying virtual $method after input rejection (${error.message})")
            Thread.sleep(RETRY_SETTLE_MILLIS)
            ensureAwake()
            ShizukuPrimitives.run(injector, method, params)
            Log.i(TAG, "Recovered virtual $method on retry")
        }
        synchronized(frameState.lock) {
            frameState.lastInputSequence = frameState.sequence
            frameState.lastInputNanos = System.nanoTime()
        }
    }

    fun close() {
        if (!closed.compareAndSet(false, true)) return
        frameState.close()
        runCatching { virtualDisplay.release() }.onFailure { Log.w(TAG, "Virtual display release failed", it) }
        readerThread.quitSafely()
    }

    private fun ensureAwake(allowSharedWake: Boolean = false) {
        check(!closed.get() && !Thread.currentThread().isInterrupted) { "Virtual display is closed" }
        if (isDisplayInteractive(powerManager, displayId, virtualDisplay.display)) return
        check(!sharedPowerGroup || allowSharedWake) { "The virtual display shares the phone’s power state. Wake the phone and try again." }
        checkNotNull(powerManager) { "This Android build cannot wake the virtual display independently." }
        wakeDisplay(powerManager, displayId)
        val deadline = SystemClock.uptimeMillis() + WAKE_TIMEOUT_MILLIS
        while (!isDisplayInteractive(powerManager, displayId, virtualDisplay.display)) {
            check(!closed.get() && SystemClock.uptimeMillis() < deadline) { "The virtual display did not wake." }
            Thread.sleep(25)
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
        private val closed: AtomicBoolean,
    ) : ShizukuPrimitives.InputInjector {
        private val setDisplayIdMethod = InputEvent::class.java.getMethod("setDisplayId", Int::class.javaPrimitiveType)
        private val injectMethod =
            inputManager.javaClass.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)

        override fun injectMotion(event: MotionEvent): Boolean = inject(event)

        override fun injectKey(event: KeyEvent): Boolean = inject(event)

        override fun performGlobal(action: Int): Boolean =
            when (action) {
                ScreenPrimitives.GLOBAL_BACK -> sendKeyCode(KeyEvent.KEYCODE_BACK)
                ScreenPrimitives.GLOBAL_HOME -> launchVirtualPanel(displayId, APPS_ACTIVITY)
                ScreenPrimitives.GLOBAL_NOTIFICATIONS, 8 -> launchVirtualPanel(displayId, NOTIFICATIONS_ACTIVITY)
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
            if (!inject(down)) return false
            if (!inject(up)) {
                throw ShizukuPrimitives.Failure("the key was only partly delivered", dispatched = true, recoverable = true)
            }
            return true
        }

        private fun inject(event: InputEvent): Boolean =
            try {
                check(!closed.get() && !Thread.currentThread().isInterrupted) { "Virtual input was cancelled." }
                setDisplayIdMethod.invoke(event, displayId)
                injectMethod.invoke(inputManager, event, INJECT_MODE_WAIT_FOR_RESULT) as Boolean
            } catch (error: InvocationTargetException) {
                throw error.targetException
            }
    }

    companion object {
        private const val TAG = "FreefallVirtualDisplay"
        private const val SHELL_PACKAGE = "com.android.shell"
        private const val FREEFALL_RELEASE_PACKAGE = "io.github.colonelpanic8.freefall"
        private const val FREEFALL_DEBUG_PACKAGE = "io.github.colonelpanic8.freefall.debug"
        private const val APPS_ACTIVITY = "io.github.colonelpanic8.freefall.control.VirtualAppsActivity"
        private const val NOTIFICATIONS_ACTIVITY = "io.github.colonelpanic8.freefall.notifications.VirtualNotificationsActivity"
        private const val INJECT_MODE_WAIT_FOR_RESULT = 1
        private const val FIRST_FRAME_TIMEOUT_MILLIS = 4_000L
        private const val WAKE_TIMEOUT_MILLIS = 1_500L
        private const val RETRY_SETTLE_MILLIS = 50L

        private val VIRTUAL_DISPLAY_FLAG_NAMES =
            listOf(
                "VIRTUAL_DISPLAY_FLAG_PUBLIC",
                "VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY",
                "VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH",
                "VIRTUAL_DISPLAY_FLAG_ROTATES_WITH_CONTENT",
                "VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL",
                "VIRTUAL_DISPLAY_FLAG_TRUSTED",
                "VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP",
                "VIRTUAL_DISPLAY_FLAG_OWN_FOCUS",
                "VIRTUAL_DISPLAY_FLAG_STEAL_TOP_FOCUS_DISABLED",
                "VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED",
                "VIRTUAL_DISPLAY_FLAG_TOUCH_FEEDBACK_DISABLED",
            )

        fun open(
            width: Int,
            height: Int,
            densityDpi: Int,
            allowSharedWake: Boolean,
        ): ShizukuVirtualDisplay {
            require(width in 320..2400 && height in 320..2400) { "Invalid virtual display dimensions" }
            require(densityDpi in 120..640) { "Invalid virtual display density" }

            val frameState = FrameState()
            val readerThread = HandlerThread("freefall-virtual-display")
            var opened: VirtualDisplay? = null
            return try {
                readerThread.start()
                val surface = frameState.newSurface(width, height, readerThread)
                val virtualDisplay = createVirtualDisplay(width, height, densityDpi, surface, collectFlags())
                opened = virtualDisplay
                val inputManager = obtainInputManager()
                val powerManager = runCatching { obtainPowerManager() }.getOrNull()
                ShizukuVirtualDisplay(
                    width = width,
                    height = height,
                    readerThread = readerThread,
                    virtualDisplay = virtualDisplay,
                    frameState = frameState,
                    inputManager = inputManager,
                    powerManager = powerManager,
                ).apply { prime(allowSharedWake) }
            } catch (error: Throwable) {
                frameState.close()
                runCatching { opened?.release() }.onFailure(error::addSuppressed)
                runCatching { readerThread.quitSafely() }.onFailure(error::addSuppressed)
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
                combined = combined or
                    runCatching {
                        DisplayManager::class.java.getField(name).getInt(null)
                    }.getOrDefault(0)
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
            powerManager: Any,
            displayId: Int,
        ) {
            powerManager.javaClass
                .getMethod(
                    "wakeUpWithDisplayId",
                    Long::class.javaPrimitiveType,
                    Int::class.javaPrimitiveType,
                    String::class.java,
                    String::class.java,
                    Int::class.javaPrimitiveType,
                ).invoke(powerManager, SystemClock.uptimeMillis(), 0, "freefall-virtual", SHELL_PACKAGE, displayId)
        }

        private fun launchVirtualPanel(
            displayId: Int,
            activity: String,
        ): Boolean {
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
                        "$pkg/$activity",
                    ).redirectErrorStream(true).redirectOutput(File("/dev/null")).start()
                try {
                    process.waitFor(3, TimeUnit.SECONDS) && process.exitValue() == 0
                } finally {
                    if (process.isAlive) process.destroyForcibly()
                }
            }.onFailure {
                Log.w(TAG, "Could not launch $activity on display $displayId", it)
            }.getOrDefault(false)
        }

        private fun imageToBitmap(
            image: Image,
            width: Int,
            height: Int,
        ): Bitmap {
            val plane = image.planes[0]
            val buffer = plane.buffer.duplicate().apply { rewind() }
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
