package io.github.colonelpanic8.freefall

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import android.widget.Toast
import androidx.core.content.ContextCompat
import io.github.colonelpanic8.freefall.auth.ChatGptAccount
import io.github.colonelpanic8.freefall.auth.ChatGptAccountStore
import io.github.colonelpanic8.freefall.auth.ChatGptSignIn
import io.github.colonelpanic8.freefall.auth.SignInState
import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.control.PortalClient
import io.github.colonelpanic8.freefall.control.PortalHealth
import io.github.colonelpanic8.freefall.control.ScreenControlStatus
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import io.github.colonelpanic8.freefall.control.ScreenRouteStatus
import io.github.colonelpanic8.freefall.control.ShizukuControlHost
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.notifications.FreefallNotificationListener
import io.github.colonelpanic8.freefall.service.FreefallService
import io.github.colonelpanic8.freefall.service.NotificationSnapshot
import io.github.colonelpanic8.freefall.skydive.AndroidSkydiveSession
import io.github.colonelpanic8.freefall.skydive.PhoneActionStep
import io.github.colonelpanic8.freefall.skydive.ScreenRoute
import io.github.colonelpanic8.freefall.skydive.ScreenWebRtcFactory
import io.github.colonelpanic8.freefall.skydive.SessionOutcome
import io.github.colonelpanic8.freefall.skydive.SessionPhase
import io.github.colonelpanic8.freefall.skydive.SessionResult
import io.github.colonelpanic8.freefall.skydive.SkydiveAgent
import io.github.colonelpanic8.freefall.skydive.SkydiveSignaling
import io.github.colonelpanic8.freefall.skydive.VirtualPreviewFrame
import io.github.colonelpanic8.freefall.skydive.overlay.overlayPermissionGranted
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import okhttp3.OkHttpClient

enum class SessionMode {
    SCREEN_SHARE,
    VOICE_ASSISTANT,
}

internal data class SessionProfile(
    val mode: SessionMode,
    val virtualDisplay: Boolean,
    val forceLiveMic: Boolean,
    val forceTts: Boolean,
)

sealed interface AssistantLaunchResult {
    data class Started(
        val virtualDisplay: Boolean,
        val assistantMode: Boolean = false,
    ) : AssistantLaunchResult

    data object AlreadyActive : AssistantLaunchResult

    data class NeedsSetup(
        val reason: String,
    ) : AssistantLaunchResult
}

data class SessionUiState(
    val active: Boolean = false,
    val virtualDisplay: Boolean = false,
    val assistantMode: Boolean = false,
    val phase: SessionPhase = SessionPhase.CONNECTING,
    val statusLine: String = "",
    val latestReply: String? = null,
    val steps: List<PhoneActionStep> = emptyList(),
    val effects: Int = 0,
    val micMuted: Boolean = false,
    val speaking: Boolean = false,
    val lastResult: SessionResult? = null,
    val errorBanner: String? = null,
)

class FreefallController(
    private val app: Context,
    val settings: FreefallSettings,
    val accountStore: ChatGptAccountStore,
    val shizukuHost: ShizukuControlHost?,
    private val webRtcFactory: ScreenWebRtcFactory,
    val backgroundSince: StateFlow<Long?>,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val portalHttp by lazy { OkHttpClient() }
    private val signInHelper = ChatGptSignIn(save = accountStore::save)
    private var signInJob: Job? = null

    private val mutableSession = MutableStateFlow(SessionUiState())
    val sessionState: StateFlow<SessionUiState> = mutableSession.asStateFlow()

    private val mutableScreenControl = MutableStateFlow(ScreenControlStatus())
    val screenControl: StateFlow<ScreenControlStatus> = mutableScreenControl.asStateFlow()

    private val mutableVirtualPreview = MutableStateFlow<VirtualPreviewFrame?>(null)
    val virtualPreview: StateFlow<VirtualPreviewFrame?> = mutableVirtualPreview.asStateFlow()

    val account: StateFlow<ChatGptAccount?> = accountStore.account
    val signInState: StateFlow<SignInState> = signInHelper.state
    val virtualDisplaySupported: Boolean get() = shizukuHost != null && Build.VERSION.SDK_INT >= 33

    private var activeJob: Job? = null
    private var activeAgent: SkydiveAgent? = null
    private var activeSession: AndroidSkydiveSession? = null
    private var activeProfile: SessionProfile? = null
    private val routeErrors = mutableMapOf<String, String>()

    init {
        shizukuHost?.setOnAccessChanged(::refreshScreenControl)
    }

    fun refreshScreenControl() {
        scope.launch {
            val routes =
                settings.current.backends.map { id ->
                    if (id == "portal") {
                        probePortalRoute()
                    } else {
                        probeShizukuRoute()
                    }
                }
            mutableScreenControl.value = ScreenControlStatus(routes)
        }
    }

    fun startSignIn() {
        if (signInJob?.isActive == true) return
        signInJob = scope.launch { signInHelper.run() }
    }

    fun cancelSignIn() {
        signInJob?.cancel()
        signInJob = null
        signInHelper.reset()
    }

    fun signOut() {
        cancelSignIn()
        endSession()
        accountStore.clear()
    }

    fun requestShizukuAccess() {
        val host = shizukuHost ?: return
        scope.launch {
            val result = host.requestAccess()
            if (result == ShizukuControlHost.ALLOWED) {
                routeErrors.remove("shizuku")
                routeErrors.remove("shizuku-virtual")
                mutableSession.value = mutableSession.value.copy(errorBanner = null)
            } else {
                if (host.accessStatus() == ShizukuControlHost.ALLOWED) {
                    routeErrors["shizuku"] = result
                }
                mutableSession.value = mutableSession.value.copy(errorBanner = result)
                Toast.makeText(app, result, Toast.LENGTH_LONG).show()
                if (result == ShizukuControlHost.SERVER_STOPPED) {
                    host.openShizukuApp()
                }
            }
            refreshScreenControl()
        }
    }

    fun openShizukuApp() {
        val host = shizukuHost ?: return
        if (!host.openShizukuApp()) {
            mutableSession.value = mutableSession.value.copy(errorBanner = ShizukuControlHost.NOT_INSTALLED)
            Toast.makeText(app, ShizukuControlHost.NOT_INSTALLED, Toast.LENGTH_LONG).show()
        }
    }

    fun restartShizukuHelper() {
        val host = shizukuHost ?: return
        scope.launch {
            val outcome = runCatching { host.restartHelper() }
            if (outcome.isSuccess) {
                routeErrors.remove("shizuku")
                routeErrors.remove("shizuku-virtual")
                mutableSession.value = mutableSession.value.copy(errorBanner = null)
                Toast.makeText(app, "Shizuku helper restarted.", Toast.LENGTH_SHORT).show()
            } else {
                val message = outcome.exceptionOrNull()?.message ?: ShizukuControlHost.SERVER_STOPPED
                routeErrors["shizuku"] = message
                mutableSession.value = mutableSession.value.copy(errorBanner = message)
                Toast.makeText(app, message, Toast.LENGTH_LONG).show()
            }
            refreshScreenControl()
        }
    }

    fun clearErrorBanner() {
        mutableSession.value = mutableSession.value.copy(errorBanner = null)
    }

    fun startOrFollowUp(
        prompt: String?,
        returnToSharedApp: () -> Unit,
    ) {
        val clean = prompt?.trim().orEmpty()
        val runningAgent = activeAgent
        if (runningAgent != null && mutableSession.value.active) {
            if (clean.isNotEmpty()) {
                runningAgent.sendFollowUp(clean)
            }
            if (!mutableSession.value.virtualDisplay) returnToSharedApp()
            return
        }
        val profile =
            SessionProfile(
                mode = SessionMode.SCREEN_SHARE,
                virtualDisplay = settings.current.virtualDisplay && virtualDisplaySupported,
                forceLiveMic = false,
                forceTts = false,
            )
        startSession(clean, profile, returnToSharedApp)
    }

    fun startVoiceAssistant(
        prompt: String? = null,
        returnToSharedApp: () -> Unit = {},
    ) {
        val clean = prompt?.trim().orEmpty()
        val runningAgent = activeAgent
        if (runningAgent != null && mutableSession.value.active) {
            if (clean.isNotEmpty()) {
                runningAgent.sendFollowUp(clean)
            }
            if (!mutableSession.value.virtualDisplay) returnToSharedApp()
            return
        }
        val profile =
            SessionProfile(
                mode = SessionMode.VOICE_ASSISTANT,
                virtualDisplay = virtualDisplaySupported,
                forceLiveMic = true,
                forceTts = true,
            )
        startSession(clean, profile, returnToSharedApp)
    }

    private fun startSession(
        cleanPrompt: String,
        profile: SessionProfile,
        returnToSharedApp: () -> Unit,
    ) {
        if (!accountStore.signedIn) {
            mutableSession.value = mutableSession.value.copy(errorBanner = "Sign in to ChatGPT before starting Freefall.")
            return
        }
        val assistantMode = profile.mode == SessionMode.VOICE_ASSISTANT
        val micWanted = profile.forceLiveMic || settings.current.liveMic
        activeProfile = profile
        mutableSession.value =
            SessionUiState(
                active = true,
                virtualDisplay = profile.virtualDisplay,
                assistantMode = assistantMode,
                phase = SessionPhase.CONNECTING,
                statusLine =
                    when {
                        assistantMode -> "Starting voice assistant…"
                        profile.virtualDisplay -> "Starting virtual display…"
                        else -> "Starting Freefall…"
                    },
                micMuted = !micWanted || !hasMicPermission(),
            )
        activeJob =
            scope.launch {
                Log.i(TAG, "Starting session mode=${profile.mode} virtual=${profile.virtualDisplay}")
                val promoted = FreefallService.ensureStarted(app)
                if (!promoted) {
                    Log.w(TAG, "FreefallService foreground promotion failed")
                    activeProfile = null
                    mutableSession.value =
                        SessionUiState(
                            active = false,
                            errorBanner = "Android did not allow Freefall to run in the background.",
                        )
                    return@launch
                }
                val session = createSession(profile)
                val agent = SkydiveAgent(session)
                activeSession = session
                activeAgent = agent
                if (!profile.virtualDisplay) returnToSharedApp()
                try {
                    val result =
                        agent.run(cleanPrompt) { progress ->
                            mutableSession.value =
                                mutableSession.value.copy(
                                    active = true,
                                    phase = progress.phase,
                                    statusLine = progress.statusLine,
                                    latestReply = progress.latestReply ?: mutableSession.value.latestReply,
                                    steps = progress.steps,
                                    effects = progress.effects,
                                )
                        }
                    Log.i(TAG, "Session finished outcome=${result.outcome} effects=${result.effects} summary=${result.summary}")
                    mutableSession.value =
                        SessionUiState(
                            active = false,
                            latestReply = result.latestReply ?: mutableSession.value.latestReply,
                            steps = result.steps,
                            effects = result.effects,
                            lastResult = result,
                            errorBanner =
                                result.summary.takeIf {
                                    result.outcome == SessionOutcome.FAILED ||
                                        result.outcome == SessionOutcome.UNKNOWN
                                },
                        )
                } catch (error: CancellationException) {
                    throw error
                } finally {
                    if (activeAgent === agent) {
                        activeAgent = null
                        activeSession = null
                        activeJob = null
                        activeProfile = null
                    }
                    mutableVirtualPreview.value = null
                    FreefallService.stop(app)
                    refreshScreenControl()
                }
            }
    }

    fun endSession() {
        activeAgent?.cancel()
        if (activeAgent == null && mutableSession.value.active) {
            activeJob?.cancel()
            mutableSession.value = mutableSession.value.copy(active = false)
            FreefallService.stop(app)
        }
    }

    fun toggleMute() {
        activeSession?.toggleMute()
    }

    /**
     * Stops spoken TTS playback and aborts remaining queued inputs in the current batch without
     * closing the session, immediately returning to listening.
     */
    fun interruptCurrentOutput() {
        if (!mutableSession.value.active) return
        activeSession?.interrupt()
        activeAgent?.interruptCurrentWork()
        mutableSession.value =
            mutableSession.value.copy(
                speaking = false,
                phase =
                    if (mutableSession.value.phase == SessionPhase.CONNECTING) {
                        SessionPhase.CONNECTING
                    } else {
                        SessionPhase.LISTENING
                    },
            )
    }

    fun startFromAssistant(locked: Boolean): AssistantLaunchResult {
        if (mutableSession.value.active) return AssistantLaunchResult.AlreadyActive
        if (!accountStore.signedIn) {
            return AssistantLaunchResult.NeedsSetup("Open Freefall to sign in to ChatGPT.")
        }
        val handsFree = settings.current.assistantHandsFree
        if (!handsFree && !settings.current.liveMic) {
            return AssistantLaunchResult.NeedsSetup("Turn on Live microphone in Freefall to use voice assistant.")
        }
        if (!hasMicPermission()) {
            return AssistantLaunchResult.NeedsSetup("Open Freefall to allow microphone access.")
        }
        val useVirtual =
            if (handsFree) {
                virtualDisplaySupported
            } else {
                settings.current.virtualDisplay && virtualDisplaySupported
            }
        if (locked && !useVirtual) {
            val detail =
                if (!virtualDisplaySupported) {
                    "Locked assistant mode requires Android 13 or later with Shizuku."
                } else {
                    "Enable Voice assistant mode or Virtual display in Freefall settings to use Freefall while locked."
                }
            return AssistantLaunchResult.NeedsSetup(detail)
        }
        val profile =
            SessionProfile(
                mode = if (handsFree) SessionMode.VOICE_ASSISTANT else SessionMode.SCREEN_SHARE,
                virtualDisplay = useVirtual,
                forceLiveMic = handsFree,
                forceTts = handsFree,
            )
        startSession(cleanPrompt = "", profile = profile, returnToSharedApp = {})
        return AssistantLaunchResult.Started(virtualDisplay = useVirtual, assistantMode = handsFree)
    }

    fun sendVirtualTap(
        normX: Float,
        normY: Float,
    ) {
        val frame = mutableVirtualPreview.value ?: return
        val host = shizukuHost ?: return
        if (!mutableSession.value.active || !mutableSession.value.virtualDisplay) return
        val x = (normX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt()
        val y = (normY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt()
        scope.launch {
            runCatching { host.asVirtualTransport().command(ScreenPrimitives.tap(ScreenPoint(x, y))) }
        }
    }

    fun sendVirtualSwipe(
        normStartX: Float,
        normStartY: Float,
        normEndX: Float,
        normEndY: Float,
    ) {
        val frame = mutableVirtualPreview.value ?: return
        val host = shizukuHost ?: return
        if (!mutableSession.value.active || !mutableSession.value.virtualDisplay) return
        val start =
            ScreenPoint(
                (normStartX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt(),
                (normStartY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt(),
            )
        val end =
            ScreenPoint(
                (normEndX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt(),
                (normEndY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt(),
            )
        scope.launch {
            runCatching { host.asVirtualTransport().command(ScreenPrimitives.swipe(start, end, 300)) }
        }
    }

    fun sendVirtualGlobal(action: Int) {
        val host = shizukuHost ?: return
        if (!mutableSession.value.active || !mutableSession.value.virtualDisplay) return
        scope.launch {
            runCatching { host.asVirtualTransport().command(ScreenPrimitives.global(action)) }
        }
    }

    fun interruptSession(reason: String) {
        activeAgent?.cancel()
        mutableSession.value = mutableSession.value.copy(active = false, errorBanner = reason)
    }

    fun isSessionActive(): Boolean = mutableSession.value.active

    fun wantsMicrophone(): Boolean {
        val micWanted = activeProfile?.forceLiveMic == true || settings.current.liveMic
        return micWanted && hasMicPermission() && mutableSession.value.active
    }

    fun wantsWakeLock(): Boolean = mutableSession.value.active && mutableSession.value.virtualDisplay

    fun notificationSnapshot(): NotificationSnapshot {
        val state = mutableSession.value
        val virtual = state.virtualDisplay
        val paused = !virtual && backgroundSince.value == null
        val suffix =
            when {
                state.assistantMode -> "Voice assistant"
                virtual -> "Virtual display"
                else -> "Freefall"
            }
        val title =
            when {
                paused -> "Paused · open in Freefall"
                state.phase == SessionPhase.CONNECTING -> "Connecting · $suffix"
                state.speaking -> "Speaking · $suffix"
                state.phase == SessionPhase.ACTING -> "Acting · $suffix"
                state.micMuted -> "Mic off · $suffix"
                else -> "Listening · $suffix"
            }
        val details =
            when {
                paused -> {
                    state.latestReply ?: "Sharing paused while Freefall is open."
                }

                state.assistantMode -> {
                    state.latestReply
                        ?: state.statusLine.ifBlank { "Listening with virtual display and spoken replies." }
                }

                virtual -> {
                    state.latestReply ?: state.statusLine.ifBlank { "Operating apps on a virtual display." }
                }

                else -> {
                    state.latestReply ?: state.statusLine.ifBlank { "Sharing your screen with Skydive." }
                }
            }
        val micWanted = activeProfile?.forceLiveMic == true || settings.current.liveMic
        val canInterrupt =
            !paused &&
                (state.speaking || state.phase == SessionPhase.ACTING || state.phase == SessionPhase.THINKING)
        return NotificationSnapshot(
            title = title,
            details = details,
            pausedInApp = paused,
            micMuted = state.micMuted,
            canToggleMic = micWanted && hasMicPermission(),
            canInterrupt = canInterrupt,
        )
    }

    private fun hasMicPermission(): Boolean =
        ContextCompat.checkSelfPermission(app, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    private fun microphoneProblem(forceLiveMic: Boolean = false): String? =
        when {
            !forceLiveMic && !settings.current.liveMic -> "The microphone is off in Freefall."
            !hasMicPermission() -> "Allow Freefall to use the microphone."
            FreefallService.microphoneRefused -> "Android did not allow background microphone access."
            else -> null
        }

    private fun createSession(profile: SessionProfile): AndroidSkydiveSession {
        val current = settings.current
        val virtual = profile.virtualDisplay
        val routes =
            if (virtual) {
                val host = shizukuHost
                if (host != null) {
                    val report: (String?) -> Unit = { err ->
                        if (err == null) routeErrors.remove("shizuku-virtual") else routeErrors["shizuku-virtual"] = err
                    }
                    listOf(
                        ScreenRoute(
                            name = "shizuku-virtual",
                            transport = host.asVirtualTransport(),
                            problem = host::unavailableReason,
                            report = report,
                            capture = host::virtualVideoFrame,
                            supportsPinch = true,
                            virtualDisplay = true,
                            prepare = { host.openVirtualDisplay() },
                            release = host::closeVirtualDisplay,
                        ),
                    )
                } else {
                    emptyList()
                }
            } else {
                current.backends.mapNotNull { name ->
                    val report: (String?) -> Unit = { err ->
                        if (err == null) routeErrors.remove(name) else routeErrors[name] = err
                    }
                    if (name == "portal") {
                        ScreenRoute(name, portalClient(), ::portalProblem, report)
                    } else {
                        val host = shizukuHost ?: return@mapNotNull null
                        ScreenRoute(name, host.asTransport(), host::unavailableReason, report, host::videoFrame, supportsPinch = true)
                    }
                }
            }
        val notificationsSummary =
            if (virtual && FreefallNotificationListener.isPermissionGranted(app)) {
                FreefallNotificationListener.refresh()
                FreefallNotificationListener.formatPromptSummary()
            } else {
                null
            }
        val signaling =
            SkydiveSignaling(
                access = SubscriptionAccess(accountStore),
                effort = current.effort,
                replies =
                    if (!virtual && overlayPermissionGranted(app)) {
                        SkydiveSignaling.Replies.OVERLAY
                    } else {
                        SkydiveSignaling.Replies.IN_APP
                    },
                virtualDisplay = virtual,
                ttsReplies = profile.forceTts || current.ttsMode != TtsMode.OFF,
                notificationsSummary = notificationsSummary,
            )
        return AndroidSkydiveSession(
            context = app,
            factory = webRtcFactory,
            signaler = signaling,
            routes = routes,
            settings = settings,
            backgroundSince = backgroundSince,
            forceTts = profile.forceTts,
            microphone = { microphoneProblem(forceLiveMic = profile.forceLiveMic) },
            unavailable = {
                if (!accountStore.signedIn) "Freefall stopped because you signed out of ChatGPT." else null
            },
            onOpenApp = { openSettings ->
                val intent =
                    Intent(app, MainActivity::class.java).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                        if (openSettings) putExtra(MainActivity.EXTRA_OPEN_SETTINGS, true)
                    }
                app.startActivity(intent)
            },
            onEndRequested = ::endSession,
            onMuteChanged = { muted ->
                mutableSession.value = mutableSession.value.copy(micMuted = muted)
            },
            onSpeakingChanged = { speaking ->
                mutableSession.value = mutableSession.value.copy(speaking = speaking)
            },
            onPreviewFrame = { frame ->
                mutableVirtualPreview.value = frame
            },
        )
    }

    private fun portalClient() =
        PortalClient(
            port = settings.current.portalPort,
            token = { settings.portalToken() ?: error("Save Portal's token in Freefall settings.") },
            client = portalHttp,
        )

    private suspend fun portalHealth(): PortalHealth? {
        val token = settings.portalToken() ?: return null
        return PortalClient(settings.current.portalPort, { token }, portalHttp).health()
    }

    private suspend fun portalProblem(): String? =
        when (portalHealth()) {
            null -> "Save Portal's token in settings to use Portal."
            PortalHealth.READY -> null
            PortalHealth.UNAUTHORIZED -> "Portal rejected the saved token."
            PortalHealth.UNREACHABLE -> "Portal is not responding on 127.0.0.1:${settings.current.portalPort}."
        }

    private suspend fun probeShizukuRoute(): ScreenRouteStatus {
        val host = shizukuHost
        if (host == null) {
            return ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.SETUP_NEEDED, "Requires Android 11 or later.")
        }
        val status = host.accessStatus()
        val errorKey = if (settings.current.virtualDisplay && virtualDisplaySupported) "shizuku-virtual" else "shizuku"
        val lastErr = routeErrors[errorKey]
        return when {
            status != ShizukuControlHost.ALLOWED -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.SETUP_NEEDED, status)
            }

            lastErr != null -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.ERROR, lastErr)
            }

            else -> {
                ScreenRouteStatus("shizuku", "Shizuku", ScreenRouteStatus.Health.READY, status)
            }
        }
    }

    private suspend fun probePortalRoute(): ScreenRouteStatus {
        val problem = portalProblem()
        return when {
            problem == null -> {
                ScreenRouteStatus(
                    "portal",
                    "Portal",
                    ScreenRouteStatus.Health.READY,
                    "Connected on port ${settings.current.portalPort}.",
                )
            }

            !settings.current.hasPortalToken -> {
                ScreenRouteStatus("portal", "Portal", ScreenRouteStatus.Health.SETUP_NEEDED, problem)
            }

            else -> {
                ScreenRouteStatus("portal", "Portal", ScreenRouteStatus.Health.ERROR, problem)
            }
        }
    }

    private companion object {
        const val TAG = "FreefallController"
    }
}
