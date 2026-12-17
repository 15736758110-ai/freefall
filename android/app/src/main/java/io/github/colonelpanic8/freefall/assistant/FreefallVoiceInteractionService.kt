package io.github.colonelpanic8.freefall.assistant

import android.content.Intent
import android.service.voice.VoiceInteractionService
import android.util.Log

class FreefallVoiceInteractionService : VoiceInteractionService() {
    override fun onLaunchVoiceAssistFromKeyguard() {
        try {
            startActivity(
                Intent(this, AssistantActivity::class.java)
                    .putExtra(AssistantActivity.EXTRA_FROM_KEYGUARD, true)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            )
        } catch (error: RuntimeException) {
            Log.w("FreefallAssistant", "Unable to show the lock-screen activity", error)
            showSession(null, 0)
        }
    }
}
