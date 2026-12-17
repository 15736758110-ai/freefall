package io.github.colonelpanic8.freefall.notifications

import android.app.Activity
import android.app.ActivityOptions
import android.app.Notification
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Log
import androidx.core.app.NotificationManagerCompat
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.ConcurrentHashMap

data class NotificationActionItem(
    val index: Int,
    val title: String,
    val hasRemoteInput: Boolean,
)

data class NotificationItem(
    val key: String,
    val packageName: String,
    val appLabel: String,
    val title: String,
    val text: String,
    val postTime: Long,
    val clearable: Boolean,
    val ongoing: Boolean,
    val actions: List<NotificationActionItem>,
)

/**
 * Standard Android [NotificationListenerService] that maintains an in-memory snapshot of active
 * notifications so Freefall's virtual display and Voice Assistant mode can read, open, and dismiss
 * them even while the phone is locked.
 */
class FreefallNotificationListener : NotificationListenerService() {
    override fun onListenerConnected() {
        super.onListenerConnected()
        activeListener = this
        refreshFromSystem()
    }

    override fun onListenerDisconnected() {
        if (activeListener === this) activeListener = null
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        refreshFromSystem()
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        refreshFromSystem()
    }

    private fun refreshFromSystem() {
        val raw = runCatching { activeNotifications }.getOrNull() ?: return
        val ownPackage = applicationContext.packageName
        val pm = applicationContext.packageManager
        val items = mutableListOf<NotificationItem>()
        val intents = HashMap<String, PendingIntent>()
        val actionIntents = HashMap<String, List<PendingIntent>>()

        for (sbn in raw) {
            if (sbn.packageName == ownPackage) continue
            val notification = sbn.notification ?: continue
            val isGroupSummary = (notification.flags and Notification.FLAG_GROUP_SUMMARY) != 0
            if (isGroupSummary) continue
            val (title, text) = extractTitleAndText(notification)
            if (title.isBlank() && text.isBlank()) continue

            val appLabel = resolveAppLabel(pm, sbn.packageName)
            val actions = mutableListOf<NotificationActionItem>()
            val pendingActions = mutableListOf<PendingIntent>()
            notification.actions?.forEach { action ->
                val label =
                    action.title
                        ?.toString()
                        ?.trim()
                        .orEmpty()
                val intent = action.actionIntent
                if (label.isNotEmpty() && intent != null) {
                    val hasRemote = !action.remoteInputs.isNullOrEmpty()
                    if (!hasRemote) {
                        actions += NotificationActionItem(pendingActions.size, label, hasRemoteInput = false)
                        pendingActions += intent
                    }
                }
            }
            notification.contentIntent?.let { intents[sbn.key] = it }
            if (pendingActions.isNotEmpty()) actionIntents[sbn.key] = pendingActions

            items +=
                NotificationItem(
                    key = sbn.key,
                    packageName = sbn.packageName,
                    appLabel = appLabel,
                    title = title,
                    text = text,
                    postTime = sbn.postTime,
                    clearable = sbn.isClearable,
                    ongoing = sbn.isOngoing,
                    actions = actions,
                )
        }

        val sorted =
            items
                .sortedWith(compareBy<NotificationItem> { it.ongoing }.thenByDescending { it.postTime })
                .take(MAX_SNAPSHOT_ITEMS)

        synchronized(intentLock) {
            contentIntents.clear()
            contentIntents.putAll(intents)
            actionPendingIntents.clear()
            actionPendingIntents.putAll(actionIntents)
        }
        mutableNotifications.value = sorted
    }

    companion object {
        private const val TAG = "FreefallNotifListener"
        private const val MAX_SNAPSHOT_ITEMS = 25
        private const val MAX_PROMPT_TEXT_CHARS = 140

        @Volatile
        private var activeListener: FreefallNotificationListener? = null
        private val labelCache = ConcurrentHashMap<String, String>()
        private val intentLock = Any()
        private val contentIntents = HashMap<String, PendingIntent>()
        private val actionPendingIntents = HashMap<String, List<PendingIntent>>()

        private val mutableNotifications = MutableStateFlow<List<NotificationItem>>(emptyList())
        val notifications: StateFlow<List<NotificationItem>> = mutableNotifications.asStateFlow()

        fun isPermissionGranted(context: Context): Boolean =
            runCatching {
                NotificationManagerCompat.getEnabledListenerPackages(context).contains(context.packageName)
            }.getOrDefault(false)

        fun refresh() {
            activeListener?.refreshFromSystem()
        }

        fun dismiss(key: String): Boolean {
            val listener = activeListener ?: return false
            return runCatching {
                listener.cancelNotification(key)
                true
            }.onFailure { Log.w(TAG, "Failed to dismiss notification", it) }.getOrDefault(false)
        }

        fun dismissAll(): Boolean {
            val listener = activeListener ?: return false
            return runCatching {
                listener.cancelAllNotifications()
                true
            }.onFailure { Log.w(TAG, "Failed to clear notifications", it) }.getOrDefault(false)
        }

        fun triggerAction(
            key: String,
            actionIndex: Int,
        ): Boolean {
            val pending =
                synchronized(intentLock) {
                    actionPendingIntents[key]?.getOrNull(actionIndex)
                } ?: return false
            return runCatching {
                sendPendingIntent(pending, displayId = null)
                true
            }.onFailure { Log.w(TAG, "Failed to run notification action", it) }.getOrDefault(false)
        }

        fun openNotification(
            item: NotificationItem,
            activity: Activity,
        ): Boolean {
            val displayId =
                if (Build.VERSION.SDK_INT >= 30) {
                    activity.display?.displayId
                } else {
                    null
                }
            val pending = synchronized(intentLock) { contentIntents[item.key] }
            if (pending != null) {
                val sent =
                    runCatching {
                        sendPendingIntent(pending, displayId = displayId)
                        true
                    }.onFailure { Log.w(TAG, "ContentIntent send failed; falling back to app launch", it) }.getOrDefault(false)
                if (sent) return true
            }
            val launch = activity.packageManager.getLaunchIntentForPackage(item.packageName) ?: return false
            launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            return runCatching {
                val options =
                    if (displayId != null && Build.VERSION.SDK_INT >= 26) {
                        ActivityOptions.makeBasic().setLaunchDisplayId(displayId).toBundle()
                    } else {
                        null
                    }
                activity.startActivity(launch, options)
                true
            }.onFailure { Log.w(TAG, "Failed to launch app ${item.packageName}", it) }.getOrDefault(false)
        }

        fun formatPromptSummary(
            items: List<NotificationItem> = notifications.value,
            maxItems: Int = 10,
            nowMillis: Long = System.currentTimeMillis(),
        ): String? {
            val relevant = items.filterNot { it.ongoing }.take(maxItems)
            if (relevant.isEmpty()) return null
            val lines =
                relevant.map { item ->
                    val age = formatRelativeAge(item.postTime, nowMillis)
                    val headline =
                        buildString {
                            if (item.title.isNotBlank()) append(cleanLine(item.title, 60))
                            if (item.text.isNotBlank()) {
                                if (isNotEmpty()) append(" — ")
                                append(cleanLine(item.text, MAX_PROMPT_TEXT_CHARS))
                            }
                        }
                    "- ${item.appLabel} ($age): $headline"
                }
            return "Current active phone notifications (${relevant.size}):\n${lines.joinToString("\n")}"
        }

        internal fun formatRelativeAge(
            postTimeMillis: Long,
            nowMillis: Long,
        ): String {
            val deltaSeconds = ((nowMillis - postTimeMillis) / 1_000L).coerceAtLeast(0L)
            return when {
                deltaSeconds < 60L -> "just now"
                deltaSeconds < 3_600L -> "${deltaSeconds / 60L}m ago"
                deltaSeconds < 86_400L -> "${deltaSeconds / 3_600L}h ago"
                else -> "${deltaSeconds / 86_400L}d ago"
            }
        }

        private fun cleanLine(
            raw: String,
            maxChars: Int,
        ): String {
            val collapsed = raw.replace(Regex("\\s+"), " ").trim()
            return if (collapsed.length <= maxChars) collapsed else collapsed.take(maxChars - 1).trimEnd() + "…"
        }

        private fun sendPendingIntent(
            pending: PendingIntent,
            displayId: Int?,
        ) {
            if (Build.VERSION.SDK_INT >= 34) {
                val options =
                    ActivityOptions.makeBasic().apply {
                        setPendingIntentBackgroundActivityStartMode(
                            ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED,
                        )
                        if (displayId != null) setLaunchDisplayId(displayId)
                    }
                pending.send(options.toBundle())
            } else if (displayId != null && Build.VERSION.SDK_INT >= 26) {
                val options = ActivityOptions.makeBasic().setLaunchDisplayId(displayId)
                pending.send(null, 0, null, null, null, null, options.toBundle())
            } else {
                pending.send()
            }
        }

        private fun resolveAppLabel(
            pm: android.content.pm.PackageManager,
            packageName: String,
        ): String =
            labelCache.getOrPut(packageName) {
                runCatching {
                    val info = pm.getApplicationInfo(packageName, 0)
                    pm.getApplicationLabel(info).toString().takeIf { it.isNotBlank() } ?: packageName
                }.getOrDefault(packageName)
            }

        private fun extractTitleAndText(notification: Notification): Pair<String, String> {
            val extras = notification.extras ?: Bundle.EMPTY
            val conversationTitle =
                extras
                    .getCharSequence(Notification.EXTRA_CONVERSATION_TITLE)
                    ?.toString()
                    ?.trim()
                    .orEmpty()
            val title =
                conversationTitle.ifEmpty {
                    extras
                        .getCharSequence(Notification.EXTRA_TITLE)
                        ?.toString()
                        ?.trim()
                        .orEmpty()
                }
            val messages = extractMessagingLines(extras)
            val body =
                when {
                    messages.isNotEmpty() -> {
                        messages
                    }

                    else -> {
                        extras.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()?.trim()
                            ?: extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()?.trim()
                            ?: extras.getCharSequence(Notification.EXTRA_SUB_TEXT)?.toString()?.trim()
                            ?: notification.tickerText?.toString()?.trim()
                            ?: ""
                    }
                }
            return title to body
        }

        @Suppress("DEPRECATION")
        private fun extractMessagingLines(extras: Bundle): String {
            val raw = extras.getParcelableArray(Notification.EXTRA_MESSAGES) ?: return ""
            val lines =
                raw.takeLast(3).mapNotNull { entry ->
                    val bundle = entry as? Bundle ?: return@mapNotNull null
                    val text =
                        bundle
                            .getCharSequence("text")
                            ?.toString()
                            ?.trim()
                            .orEmpty()
                    if (text.isEmpty()) return@mapNotNull null
                    val sender =
                        bundle.getCharSequence("sender")?.toString()?.trim().orEmpty().ifEmpty {
                            if (Build.VERSION.SDK_INT >= 28) {
                                (bundle.getParcelable("sender_person") as? android.app.Person)
                                    ?.name
                                    ?.toString()
                                    ?.trim()
                                    .orEmpty()
                            } else {
                                ""
                            }
                        }
                    if (sender.isNotEmpty()) "$sender: $text" else text
                }
            return lines.joinToString(" | ")
        }
    }
}
