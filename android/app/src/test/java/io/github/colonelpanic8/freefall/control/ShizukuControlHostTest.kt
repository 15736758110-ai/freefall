@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.control

import android.content.ServiceConnection
import android.graphics.Bitmap
import android.os.IBinder
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.async
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ShizukuControlHostTest {
    @Test
    fun `running binder works even when default Shizuku package is absent`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = false,
                    binderAlive = true,
                    granted = true,
                )
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            assertEquals(ShizukuControlHost.ALLOWED, host.accessStatus())
            assertEquals(null, host.unavailableReason())
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
        }

    @Test
    fun `stopped binder distinguishes installed Shizuku from missing Shizuku`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val installedBridge = FakeShizukuBridge(installed = true, binderAlive = false, granted = false)
            val installedHost = ShizukuControlHost(bridge = installedBridge, mainDispatcher = dispatcher)
            assertEquals(ShizukuControlHost.SERVER_STOPPED, installedHost.accessStatus())
            assertEquals(ShizukuControlHost.SERVER_STOPPED, installedHost.requestAccess())

            val missingBridge = FakeShizukuBridge(installed = false, binderAlive = false, granted = false)
            val missingHost = ShizukuControlHost(bridge = missingBridge, mainDispatcher = dispatcher)
            assertEquals(ShizukuControlHost.NOT_INSTALLED, missingHost.accessStatus())
            assertEquals(ShizukuControlHost.NOT_INSTALLED, missingHost.requestAccess())
        }

    @Test
    fun `second Allow Shizuku tap replaces stale pending permission request`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            val firstAttempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            // User dismissed the first Shizuku dialog without a callback, then tapped Allow Shizuku again.
            val secondAttempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(2, bridge.permissionRequests)
            assertTrue(firstAttempt.isCancelled)
            assertTrue(runCatching { firstAttempt.await() }.exceptionOrNull() is CancellationException)

            bridge.granted = true
            bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = true)
            assertEquals(ShizukuControlHost.ALLOWED, secondAttempt.await())
        }

    @Test
    fun `binder death fails pending permission instead of hanging`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )

            val attempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            bridge.binderAlive = false
            bridge.deliverBinderDead()
            assertEquals(ShizukuControlHost.SERVER_STOPPED, attempt.await())
        }

    @Test
    fun `host resume resolves pending permission granted in Shizuku app`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            val attempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            bridge.granted = true
            host.onHostResumed()
            assertEquals(ShizukuControlHost.ALLOWED, attempt.await())
        }

    @Test
    fun `stalled helper binding times out and allows retry`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    bindTimeoutMillis = 500L,
                    foregroundSurfaceOverride = { true },
                )

            val firstAttempt = async(dispatcher) { host.requestAccess() }
            advanceTimeBy(600L)
            assertEquals(ShizukuControlHost.HELPER_TIMEOUT, firstAttempt.await())
            assertEquals(1, bridge.unbindCalls)

            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
        }

    @Test
    fun `cancelled bind detaches without making the next attempt wait for the old timeout`() =
        runTest {
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = StandardTestDispatcher(testScheduler),
                    foregroundSurfaceOverride = { true },
                )
            val first = async { host.requestAccess() }
            runCurrent()
            first.cancel()
            runCurrent()
            assertEquals(1, bridge.unbindCalls)
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
            assertEquals(0L, testScheduler.currentTime)
        }

    @Test
    fun `virtual display lifecycle delegates open, command, and close to Shizuku helper`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val fake = FakeDeviceControl()
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(fake) }

            val display = host.VirtualControl(42L)
            val opening = async { display.open() }
            runCurrent()
            assertEquals(7, display.displayId)
            assertEquals(Triple(720, 1600, 320), fake.openedVirtualDisplay)
            assertEquals(listOf("global"), fake.virtualCommands)
            assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME).params.toString(), fake.lastParams)
            display.onAppsReady(0)
            display.onAppsReady(6)
            runCurrent()
            assertTrue(opening.isActive)
            display.onAppsReady(7)
            opening.await()

            display.command(ScreenPrimitives.tap(ScreenPoint(120, 240)))
            assertEquals(listOf("global", "tap"), fake.virtualCommands)

            bridge.deliverBinderDead()
            val late = runCatching { display.command(ScreenPrimitives.tap(ScreenPoint(4, 5))) }
            assertTrue(late.isFailure)
            assertEquals(listOf("global", "tap"), fake.virtualCommands)
            display.close()
            assertEquals(listOf(42L, 42L, 42L, 42L), fake.leases)
            assertEquals(1, fake.closeVirtualDisplayCalls)
        }

    @Test
    fun `a wallpaper-only display never becomes ready and the caller can release it`() =
        runTest {
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val fake = FakeDeviceControl()
            val host = ShizukuControlHost(bridge, mainDispatcher = StandardTestDispatcher(testScheduler))
            bridge.onBind = { host.onHelperConnected(fake) }
            val display = host.VirtualControl(43L)
            val result = runCatching { display.open() }
            assertTrue(result.exceptionOrNull() is ShizukuUnavailableException)
            assertTrue(result.exceptionOrNull()?.message?.contains("Apps screen") == true)
            display.close()
            assertEquals(1, fake.closeVirtualDisplayCalls)
            assertEquals(null, display.displayId)
        }

    @Test
    fun `sticky binder received during init does not synchronously re-enter lazy caller`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = true,
                    binderAlive = true,
                    granted = true,
                    stickyBinderReceived = true,
                )
            var refreshes = 0

            lateinit var lazyHolder: Lazy<Pair<ShizukuControlHost, Unit>>
            val lazyHost: ShizukuControlHost by lazy {
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    onAccessChanged = {
                        lazyHolder.value.second
                        refreshes++
                    },
                )
            }
            lazyHolder =
                lazy {
                    lazyHost to Unit
                }

            assertEquals(ShizukuControlHost.ALLOWED, lazyHolder.value.first.accessStatus())
            assertEquals(0, refreshes)

            bridge.deliverBinderReceived()
            assertEquals(1, refreshes)
        }

    @Test
    fun `setOnAccessChanged receives subsequent binder and permission updates`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = true,
                    binderAlive = true,
                    granted = false,
                    stickyBinderReceived = true,
                )
            val host = ShizukuControlHost(bridge = bridge, mainDispatcher = dispatcher)
            var updates = 0
            host.setOnAccessChanged { updates++ }

            assertEquals(0, updates)
            bridge.deliverBinderReceived()
            bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = true)
            bridge.deliverBinderDead()
            assertEquals(3, updates)
        }

    private class FakeShizukuBridge(
        var installed: Boolean = true,
        var binderAlive: Boolean = true,
        var granted: Boolean = false,
        var preV11: Boolean = false,
        var stickyBinderReceived: Boolean = false,
    ) : ShizukuBridge {
        var permissionRequests = 0
        var unbindCalls = 0
        var onBind: (() -> Unit)? = null

        private var permissionResultCallback: ((Int, Boolean) -> Unit)? = null
        private var binderDeadCallback: (() -> Unit)? = null
        private var binderReceivedCallback: (() -> Unit)? = null

        override fun addListeners(
            onPermissionResult: (requestCode: Int, granted: Boolean) -> Unit,
            onBinderDead: () -> Unit,
            onBinderReceived: () -> Unit,
        ) {
            permissionResultCallback = onPermissionResult
            binderDeadCallback = onBinderDead
            binderReceivedCallback = onBinderReceived
            if (stickyBinderReceived) {
                onBinderReceived()
            }
        }

        override fun isInstalled(): Boolean = installed

        override fun openApp(): Boolean = installed

        override fun isPreV11(): Boolean = preV11

        override fun pingBinder(): Boolean = binderAlive

        override fun permissionGranted(): Boolean = granted

        override fun requestPermission(requestCode: Int) {
            permissionRequests++
        }

        override fun bindUserService(connection: ServiceConnection) {
            onBind?.invoke()
        }

        override fun unbindUserService(
            connection: ServiceConnection,
            remove: Boolean,
        ) {
            unbindCalls++
        }

        override fun isServiceAlive(service: IDeviceControl): Boolean = true

        fun deliverPermissionResult(
            requestCode: Int,
            granted: Boolean,
        ) {
            permissionResultCallback?.invoke(requestCode, granted)
        }

        fun deliverBinderDead() {
            binderDeadCallback?.invoke()
        }

        fun deliverBinderReceived() {
            binderReceivedCallback?.invoke()
        }
    }

    private class FakeDeviceControl : IDeviceControl {
        var openedVirtualDisplay: Triple<Int, Int, Int>? = null
        var closeVirtualDisplayCalls = 0
        val virtualCommands = mutableListOf<String>()
        var lastParams: String? = null
        val leases = mutableListOf<Long>()

        override fun asBinder(): IBinder? = null

        override fun destroy() = Unit

        override fun command(
            method: String?,
            params: String?,
            timeoutMillis: Long,
        ): String = """{"ok":true}"""

        override fun videoFrame(
            screenSize: IntArray?,
            timeoutMillis: Long,
        ): Bitmap? = null

        override fun openVirtualDisplay(
            leaseId: Long,
            width: Int,
            height: Int,
            densityDpi: Int,
            allowSharedWake: Boolean,
            timeoutMillis: Long,
        ): Int {
            leases += leaseId
            openedVirtualDisplay = Triple(width, height, densityDpi)
            return 7
        }

        override fun closeVirtualDisplay(leaseId: Long) {
            leases += leaseId
            closeVirtualDisplayCalls++
        }

        override fun virtualCommand(
            leaseId: Long,
            method: String?,
            params: String?,
            timeoutMillis: Long,
        ): String {
            leases += leaseId
            if (method != null) virtualCommands += method
            lastParams = params
            return """{"ok":true}"""
        }

        override fun virtualVideoFrame(
            leaseId: Long,
            screenSize: IntArray?,
            metadata: LongArray?,
            timeoutMillis: Long,
        ): Bitmap? = null
    }
}
