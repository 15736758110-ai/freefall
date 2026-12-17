package io.github.colonelpanic8.freefall.assistant

import android.bluetooth.BluetoothProfile
import android.media.AudioDeviceInfo
import io.github.colonelpanic8.freefall.assistant.HeadsetRequest.Device
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class HeadsetRequestTest {
    private val speaker = Device(1, AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, "")
    private val music = Device(2, AudioDeviceInfo.TYPE_BLUETOOTH_A2DP, "AA")
    private val headset = Device(3, AudioDeviceInfo.TYPE_BLUETOOTH_SCO, "AA")
    private val other = Device(4, AudioDeviceInfo.TYPE_BLUETOOTH_SCO, "BB")
    private val le = Device(5, AudioDeviceInfo.TYPE_BLE_HEADSET, "AA")

    @Test
    fun `originating device and profile win over the active communication route`() {
        val devices = listOf(speaker, music, other, le, headset)
        assertEquals(headset.id, HeadsetRequest("aa", BluetoothProfile.HEADSET).choose(devices, other.id))
        assertEquals(le.id, HeadsetRequest("AA", BluetoothProfile.LE_AUDIO).choose(devices, headset.id))
    }

    @Test
    fun `an absent headset does not route the call to another device`() {
        val request = HeadsetRequest("AA", BluetoothProfile.HEADSET)
        assertNull(request.choose(listOf(speaker, music, other, le), other.id))
    }

    @Test
    fun `commands without device extras use a single or active headset and avoid guessing`() {
        val request = HeadsetRequest(null, 0)
        assertEquals(headset.id, request.choose(listOf(speaker, music, headset), speaker.id))
        assertEquals(le.id, request.choose(listOf(headset, le), le.id))
        assertNull(request.choose(listOf(headset, other), speaker.id))
        assertNull(request.choose(listOf(speaker, music), null))
    }
}
