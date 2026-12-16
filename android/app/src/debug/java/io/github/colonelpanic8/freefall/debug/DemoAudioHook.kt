package io.github.colonelpanic8.freefall.debug

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.util.Log
import androidx.core.content.ContextCompat
import io.github.colonelpanic8.freefall.FreefallApplication
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

internal object DemoAudioHook {
    private const val TAG = "FreefallDemo"
    private const val ACTION_DEMO = "io.github.colonelpanic8.freefall.debug.DEMO"
    private const val SAMPLE_RATE = 48_000

    private val registered = AtomicBoolean(false)
    private val queueLock = Any()
    private val queuedClips = ArrayDeque<ClipCursor>()
    private val monitorExecutor = Executors.newSingleThreadExecutor()

    private class ClipCursor(
        val name: String,
        val pcm: ByteArray,
        var offset: Int = 0,
    )

    @Volatile
    var useVirtualMic: Boolean = false
        private set

    fun register(app: FreefallApplication) {
        if (!registered.compareAndSet(false, true)) return
        val receiver =
            object : BroadcastReceiver() {
                override fun onReceive(
                    context: Context,
                    intent: Intent,
                ) {
                    if (intent.action != ACTION_DEMO) return
                    handleCommand(app, intent)
                }
            }
        ContextCompat.registerReceiver(
            app,
            receiver,
            IntentFilter(ACTION_DEMO),
            ContextCompat.RECEIVER_EXPORTED,
        )
        log("READY", "debug demo receiver registered")
    }

    fun fillPcm16(
        buffer: ByteBuffer,
        bytes: Int,
        clearWhenEmpty: Boolean,
    ): Boolean {
        val targetBytes = if (bytes > 0) minOf(bytes, buffer.capacity()) else buffer.capacity()
        var written = 0
        var finishedName: String? = null
        synchronized(queueLock) {
            if (queuedClips.isEmpty()) {
                if (clearWhenEmpty) {
                    buffer.clear()
                    var i = 0
                    while (i < targetBytes) {
                        buffer.put(0)
                        i++
                    }
                    buffer.clear()
                }
                return false
            }
            buffer.clear()
            while (written < targetBytes && queuedClips.isNotEmpty()) {
                val head = queuedClips.first()
                val remaining = head.pcm.size - head.offset
                val take = minOf(targetBytes - written, remaining)
                buffer.put(head.pcm, head.offset, take)
                head.offset += take
                written += take
                if (head.offset >= head.pcm.size) {
                    queuedClips.removeFirst()
                    finishedName = head.name
                }
            }
            while (written < targetBytes) {
                buffer.put(0)
                written++
            }
            buffer.clear()
        }
        finishedName?.let { log("INJECT_DONE", "file=$it") }
        return true
    }

    fun log(
        event: String,
        detail: String = "",
    ) {
        if (detail.isEmpty()) {
            Log.i(TAG, event)
        } else {
            Log.i(TAG, "$event $detail")
        }
    }

    private fun handleCommand(
        app: FreefallApplication,
        intent: Intent,
    ) {
        when (intent.getStringExtra("cmd")) {
            "virtual_mic" -> {
                useVirtualMic = intent.getBooleanExtra("enabled", true)
                log("VIRTUAL_MIC", "enabled=$useVirtualMic")
            }

            "clear_queue" -> {
                synchronized(queueLock) { queuedClips.clear() }
                log("QUEUE_CLEARED")
            }

            "start" -> {
                val prompt = intent.getStringExtra("prompt")
                val goHome = intent.getBooleanExtra("go_home", true)
                log("START_CMD", "virtualMic=$useVirtualMic goHome=$goHome")
                app.controller.startOrFollowUp(prompt) {
                    if (goHome) {
                        val home =
                            Intent(Intent.ACTION_MAIN).apply {
                                addCategory(Intent.CATEGORY_HOME)
                                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                            }
                        app.startActivity(home)
                    }
                }
            }

            "stop" -> {
                log("STOP_CMD")
                app.controller.endSession()
            }

            "inject" -> {
                val fileArg = intent.getStringExtra("file")
                val monitor = intent.getBooleanExtra("monitor", true)
                if (fileArg.isNullOrBlank()) {
                    log("INJECT_ERROR", "missing file extra")
                    return
                }
                val file = resolveClipFile(app, fileArg)
                if (!file.isFile) {
                    log("INJECT_ERROR", "not found: ${file.absolutePath}")
                    return
                }
                val raw =
                    runCatching { file.readBytes() }.getOrElse { err ->
                        log("INJECT_ERROR", "read failed: ${err.message}")
                        return
                    }
                val pcm = extractPcm16(raw)
                val durationMs = (pcm.size.toLong() * 1000L) / (SAMPLE_RATE * 2L)
                synchronized(queueLock) {
                    queuedClips.addLast(ClipCursor(file.name, pcm))
                }
                log("INJECT_START", "file=${file.name} bytes=${pcm.size} ms=$durationMs monitor=$monitor")
                if (monitor) {
                    monitorExecutor.execute { playMonitor(pcm) }
                }
            }

            else -> {
                log("UNKNOWN_CMD", intent.getStringExtra("cmd").orEmpty())
            }
        }
    }

    private fun resolveClipFile(
        app: FreefallApplication,
        arg: String,
    ): File {
        val direct = File(arg)
        if (direct.isAbsolute) return direct
        app.externalCacheDir?.let { ext ->
            val candidate = File(ext, arg)
            if (candidate.isFile) return candidate
        }
        return File(app.cacheDir, arg)
    }

    private fun extractPcm16(bytes: ByteArray): ByteArray {
        if (bytes.size >= 44 &&
            bytes[0] == 'R'.code.toByte() &&
            bytes[1] == 'I'.code.toByte() &&
            bytes[2] == 'F'.code.toByte() &&
            bytes[3] == 'F'.code.toByte() &&
            bytes[8] == 'W'.code.toByte() &&
            bytes[9] == 'A'.code.toByte() &&
            bytes[10] == 'V'.code.toByte() &&
            bytes[11] == 'E'.code.toByte()
        ) {
            val bb = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
            var pos = 12
            while (pos + 8 <= bytes.size) {
                val id0 = bytes[pos].toInt().toChar()
                val id1 = bytes[pos + 1].toInt().toChar()
                val id2 = bytes[pos + 2].toInt().toChar()
                val id3 = bytes[pos + 3].toInt().toChar()
                val chunkSize = bb.getInt(pos + 4)
                val dataStart = pos + 8
                if (id0 == 'd' && id1 == 'a' && id2 == 't' && id3 == 'a' && chunkSize >= 0) {
                    val dataEnd = minOf(bytes.size, dataStart + chunkSize)
                    return bytes.copyOfRange(dataStart, dataEnd)
                }
                if (chunkSize < 0) break
                pos = dataStart + chunkSize + (chunkSize and 1)
            }
        }
        return bytes
    }

    private fun playMonitor(pcm: ByteArray) {
        val minBuf =
            AudioTrack.getMinBufferSize(
                SAMPLE_RATE,
                AudioFormat.CHANNEL_OUT_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
            )
        if (minBuf <= 0) return
        val track =
            AudioTrack
                .Builder()
                .setAudioAttributes(
                    AudioAttributes
                        .Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                        .build(),
                ).setAudioFormat(
                    AudioFormat
                        .Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                        .build(),
                ).setBufferSizeInBytes(maxOf(minBuf, SAMPLE_RATE / 5))
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
        try {
            track.play()
            var offset = 0
            while (offset < pcm.size) {
                val chunk = minOf(4800, pcm.size - offset)
                val written = track.write(pcm, offset, chunk)
                if (written <= 0) break
                offset += written
            }
            // Allow buffered tail to finish playing before releasing.
            Thread.sleep(150L)
            track.stop()
        } catch (_: Exception) {
            // Monitor audio is best-effort for demo recording.
        } finally {
            track.release()
        }
    }
}
