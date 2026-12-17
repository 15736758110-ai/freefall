package io.github.colonelpanic8.freefall.assistant

import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothProfile
import android.content.Context
import android.content.Intent
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.util.Log
import androidx.annotation.RequiresApi

internal class HeadsetRequest(
    private val address: String?,
    private val profile: Int,
) {
    internal class Device(
        val id: Int,
        val type: Int,
        val address: String,
    )

    @RequiresApi(31)
    fun choose(
        devices: List<Device>,
        activeId: Int?,
    ): Int? {
        val candidates =
            devices.filter {
                val compatible =
                    when (profile) {
                        BluetoothProfile.HEADSET -> it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
                        BluetoothProfile.LE_AUDIO -> it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                        else -> it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO || it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                    }
                compatible && (address.isNullOrBlank() || it.address.equals(address, ignoreCase = true))
            }
        return candidates.singleOrNull()?.id ?: candidates.firstOrNull { it.id == activeId }?.id
    }

    fun select(context: Context): (() -> Unit)? {
        if (Build.VERSION.SDK_INT < 31) return null
        val audio = context.getSystemService(AudioManager::class.java) ?: return null
        try {
            val devices = audio.availableCommunicationDevices
            val id = choose(devices.map { Device(it.id, it.type, it.address) }, audio.communicationDevice?.id) ?: return null
            val selected = devices.first { it.id == id }
            if (!audio.setCommunicationDevice(selected)) return null
            Log.i(TAG, "Requested headset communication route type=${selected.type}")
        } catch (_: RuntimeException) {
            Log.w(TAG, "Headset route unavailable")
            return null
        }
        return {
            try {
                audio.clearCommunicationDevice()
            } catch (_: RuntimeException) {
                Log.w(TAG, "Could not release headset route")
            }
        }
    }

    companion object {
        private const val TAG = "FreefallHeadset"

        fun from(intent: Intent): HeadsetRequest? {
            if (intent.action != Intent.ACTION_VOICE_COMMAND || Build.VERSION.SDK_INT < 31) return null
            // Android 17 identifies the headset that sent the command.
            if (Build.VERSION.SDK_INT < 37) return HeadsetRequest(null, 0)
            val device = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
            return HeadsetRequest(device?.address, intent.getIntExtra(BluetoothProfile.EXTRA_PROFILE, 0))
        }
    }
}
