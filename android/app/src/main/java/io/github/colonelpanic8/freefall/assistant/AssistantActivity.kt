package io.github.colonelpanic8.freefall.assistant

import android.app.Activity
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.speech.RecognizerIntent
import android.view.WindowManager

/** A separate task keeps the app, its settings and its preview behind the keyguard. */
class AssistantActivity : Activity() {
    private lateinit var card: AssistantCard
    private var launchPending = true
    private var restoring = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (Build.VERSION.SDK_INT >= 27) setShowWhenLocked(true)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        restoring = savedInstanceState != null
        card = AssistantCard(this, ::finish)
        setContentView(card.createView())
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        launchPending = true
        restoring = false
    }

    override fun onPostResume() {
        super.onPostResume()
        if (!launchPending) return
        launchPending = false
        if (restoring) {
            card.observe()
        } else {
            card.show(
                fromKeyguard =
                    intent.getBooleanExtra(EXTRA_FROM_KEYGUARD, false) ||
                        intent.getBooleanExtra(RecognizerIntent.EXTRA_SECURE, false),
                headset = HeadsetRequest.from(intent),
            )
        }
    }

    override fun onStop() {
        if (!isChangingConfigurations) finish()
        super.onStop()
    }

    override fun onDestroy() {
        card.destroy()
        super.onDestroy()
    }

    internal companion object {
        const val EXTRA_FROM_KEYGUARD = "from_keyguard"
    }
}
