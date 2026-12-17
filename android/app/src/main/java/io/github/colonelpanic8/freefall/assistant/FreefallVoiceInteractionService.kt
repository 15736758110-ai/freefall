package io.github.colonelpanic8.freefall.assistant

import android.service.voice.VoiceInteractionService

/**
 * Registers Freefall as an Android Digital Assistant app (Settings → Default apps → Digital
 * assistant app), allowing power-button / gesture activation including from the lock screen.
 */
class FreefallVoiceInteractionService : VoiceInteractionService()
