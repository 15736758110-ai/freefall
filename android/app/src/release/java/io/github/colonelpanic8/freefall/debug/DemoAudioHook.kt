package io.github.colonelpanic8.freefall.debug

import io.github.colonelpanic8.freefall.FreefallApplication
import java.nio.ByteBuffer

internal object DemoAudioHook {
    val useVirtualMic: Boolean = false

    fun register(app: FreefallApplication) = Unit

    fun fillPcm16(
        buffer: ByteBuffer,
        bytes: Int,
        clearWhenEmpty: Boolean,
    ): Boolean = false

    fun log(
        event: String,
        detail: String = "",
    ) = Unit
}
