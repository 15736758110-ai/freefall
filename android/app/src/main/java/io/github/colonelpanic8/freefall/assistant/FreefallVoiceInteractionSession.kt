package io.github.colonelpanic8.freefall.assistant

import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.PowerManager
import android.os.SystemClock
import android.service.voice.VoiceInteractionSession
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import io.github.colonelpanic8.freefall.AssistantLaunchResult
import io.github.colonelpanic8.freefall.FreefallApplication
import io.github.colonelpanic8.freefall.MainActivity
import io.github.colonelpanic8.freefall.SessionUiState
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.skydive.FreefallTts
import io.github.colonelpanic8.freefall.skydive.SessionPhase
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/**
 * Assistant overlay session invoked when the user triggers Android's digital assistant (including
 * while the device is locked). Starts a Freefall listening session in virtual-display mode when
 * locked, or hands off cleanly to the current app / MainActivity when unlocked.
 */
@SuppressLint("SetTextI18n")
class FreefallVoiceInteractionSession(
    context: Context,
) : VoiceInteractionSession(context) {
    private val app get() = context.applicationContext as FreefallApplication
    private val controller get() = app.controller
    private val keyguard get() = context.getSystemService(KeyguardManager::class.java)
    private val power get() = context.getSystemService(PowerManager::class.java)

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var collectJob: Job? = null
    private var noticeTts: FreefallTts? = null

    private var titleView: TextView? = null
    private var bodyView: TextView? = null
    private var interruptButton: TextView? = null
    private var muteButton: TextView? = null
    private var endButton: TextView? = null
    private var setupMessage: String? = null
    private var shownAtElapsedMs: Long = 0L

    override fun onCreateContentView(): View {
        val dp = context.resources.displayMetrics.density

        fun px(value: Float): Int = (value * dp).toInt()

        val root =
            FrameLayout(context).apply {
                layoutParams =
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    )
                setBackgroundColor(Color.argb(96, 0, 0, 0))
                setOnClickListener { hide() }
            }

        val cardBackground =
            GradientDrawable().apply {
                setColor(Color.rgb(20, 23, 28))
                cornerRadius = px(20f).toFloat()
                setStroke(px(1f), Color.rgb(54, 62, 74))
            }

        val card =
            LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                background = cardBackground
                setPadding(px(18f), px(16f), px(18f), px(16f))
                isClickable = true
                layoutParams =
                    FrameLayout
                        .LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            ViewGroup.LayoutParams.WRAP_CONTENT,
                            Gravity.BOTTOM,
                        ).apply {
                            setMargins(px(14f), px(14f), px(14f), px(28f))
                        }
            }

        val title =
            TextView(context).apply {
                text = "Freefall"
                setTextColor(Color.WHITE)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                setTypeface(typeface, Typeface.BOLD)
            }
        val body =
            TextView(context).apply {
                text = "Starting Freefall…"
                setTextColor(Color.rgb(196, 204, 214))
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                maxLines = 4
                ellipsize = TextUtils.TruncateAt.END
                setPadding(0, px(6f), 0, px(12f))
            }

        val buttonRow =
            LinearLayout(context).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.END
            }

        fun pillButton(
            label: String,
            fill: Int,
            textColor: Int,
            onClick: () -> Unit,
        ): TextView =
            TextView(context).apply {
                text = label
                setTextColor(textColor)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                setTypeface(typeface, Typeface.BOLD)
                gravity = Gravity.CENTER
                setPadding(px(14f), px(9f), px(14f), px(9f))
                background =
                    GradientDrawable().apply {
                        setColor(fill)
                        cornerRadius = px(999f).toFloat()
                    }
                layoutParams =
                    LinearLayout
                        .LayoutParams(
                            ViewGroup.LayoutParams.WRAP_CONTENT,
                            ViewGroup.LayoutParams.WRAP_CONTENT,
                        ).apply {
                            marginStart = px(8f)
                        }
                setOnClickListener { onClick() }
            }

        val interrupt =
            pillButton("Interrupt", Color.rgb(59, 130, 246), Color.WHITE) {
                controller.interruptCurrentOutput()
            }.apply {
                visibility = View.GONE
            }
        val mute =
            pillButton("Mute", Color.rgb(42, 48, 58), Color.WHITE) {
                controller.toggleMute()
            }
        val end =
            pillButton("End", Color.rgb(198, 54, 62), Color.WHITE) {
                controller.endSession()
                hide()
            }
        val close =
            pillButton("Hide", Color.rgb(42, 48, 58), Color.rgb(212, 220, 230)) {
                hide()
            }

        buttonRow.addView(interrupt)
        buttonRow.addView(mute)
        buttonRow.addView(end)
        buttonRow.addView(close)

        card.addView(title)
        card.addView(body)
        card.addView(buttonRow)
        root.addView(card)

        titleView = title
        bodyView = body
        interruptButton = interrupt
        muteButton = mute
        endButton = end
        return root
    }

    override fun onShow(
        args: Bundle?,
        showFlags: Int,
    ) {
        super.onShow(args, showFlags)
        shownAtElapsedMs = SystemClock.elapsedRealtime()
        setupMessage = null
        val locked = keyguard?.isKeyguardLocked == true || power?.isInteractive == false
        when (val result = controller.startFromAssistant(locked)) {
            is AssistantLaunchResult.Started -> {
                if (!locked && !result.virtualDisplay && !result.assistantMode) {
                    hide()
                    return
                }
                startObserving()
            }

            AssistantLaunchResult.AlreadyActive -> {
                if (controller.settings.current.assistantRetriggerInterrupt) {
                    controller.interruptCurrentOutput()
                }
                startObserving()
            }

            is AssistantLaunchResult.NeedsSetup -> {
                if (!locked) {
                    openMainApp()
                    hide()
                    return
                }
                setupMessage = result.reason
                renderSetupNotice(result.reason)
                if (controller.settings.current.ttsMode != TtsMode.OFF) {
                    noticeTts?.close()
                    noticeTts = FreefallTts(context).also { it.speak(result.reason) }
                }
            }
        }
    }

    override fun onCloseSystemDialogs() {
        // Waking DisplayGroup 0 from Doze for the virtual display makes DreamController broadcast
        // ACTION_CLOSE_SYSTEM_DIALOGS right after onShow(); keep the assistant card visible during
        // that startup wake window while still letting normal Home/system-dialog closes dismiss it.
        val sinceShowMs = SystemClock.elapsedRealtime() - shownAtElapsedMs
        if (sinceShowMs in 0L until STARTUP_CLOSE_DIALOGS_GRACE_MS && controller.sessionState.value.active) {
            return
        }
        super.onCloseSystemDialogs()
    }

    override fun onHide() {
        collectJob?.cancel()
        collectJob = null
        noticeTts?.close()
        noticeTts = null
        super.onHide()
    }

    override fun onDestroy() {
        collectJob?.cancel()
        noticeTts?.close()
        noticeTts = null
        scope.cancel()
        super.onDestroy()
    }

    private fun startObserving() {
        collectJob?.cancel()
        collectJob =
            scope.launch {
                controller.sessionState.collect { state ->
                    renderSession(state)
                }
            }
    }

    private fun renderSession(state: SessionUiState) {
        val message = setupMessage
        if (message != null && !state.active) {
            renderSetupNotice(message)
            return
        }
        val suffix =
            when {
                state.assistantMode -> " · Voice assistant"
                state.virtualDisplay -> " · Virtual display"
                else -> ""
            }
        titleView?.text =
            when {
                !state.active -> "Freefall stopped"
                state.phase == SessionPhase.CONNECTING -> "Connecting$suffix"
                state.speaking -> "Speaking$suffix"
                state.phase == SessionPhase.ACTING -> "Acting$suffix"
                state.micMuted -> "Mic muted$suffix"
                else -> "Listening$suffix"
            }
        bodyView?.text =
            when {
                !state.active -> state.errorBanner ?: state.latestReply ?: state.lastResult?.summary ?: "Session ended."
                !state.latestReply.isNullOrBlank() -> state.latestReply
                state.statusLine.isNotBlank() -> state.statusLine
                else -> "Speak a request for Freefall."
            }
        val canInterrupt =
            state.active &&
                (state.speaking || state.phase == SessionPhase.ACTING || state.phase == SessionPhase.THINKING)
        interruptButton?.visibility = if (canInterrupt) View.VISIBLE else View.GONE
        muteButton?.visibility = if (state.active) View.VISIBLE else View.GONE
        muteButton?.text = if (state.micMuted) "Unmute" else "Mute"
        endButton?.visibility = if (state.active) View.VISIBLE else View.GONE
    }

    private fun renderSetupNotice(reason: String) {
        titleView?.text = "Freefall"
        bodyView?.text = reason
        interruptButton?.visibility = View.GONE
        muteButton?.visibility = View.GONE
        endButton?.visibility = View.GONE
    }

    private fun openMainApp() {
        runCatching {
            val intent =
                Intent(context, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                }
            context.startActivity(intent)
        }.getOrNull()
    }

    private companion object {
        private const val STARTUP_CLOSE_DIALOGS_GRACE_MS = 2_000L
    }
}
