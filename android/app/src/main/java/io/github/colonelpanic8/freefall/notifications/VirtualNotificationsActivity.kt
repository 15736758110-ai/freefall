package io.github.colonelpanic8.freefall.notifications

import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import io.github.colonelpanic8.freefall.FreefallApplication
import io.github.colonelpanic8.freefall.ui.FreefallTheme

/**
 * Lightweight notification shade launched onto Freefall's virtual display so Skydive (or the user
 * via the live preview) can read, open, act on, and dismiss notifications even while locked.
 */
class VirtualNotificationsActivity : ComponentActivity() {
    private fun sessionDisplay(): Int? {
        if (Build.VERSION.SDK_INT < 33) return null
        return display?.displayId?.takeIf { (application as FreefallApplication).controller.allowsVirtualNotifications(it) }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (sessionDisplay() == null) {
            finish()
            return
        }
        val settings = (application as FreefallApplication).settings
        setContent {
            val snapshot by settings.state.collectAsState()
            val items by FreefallNotificationListener.notifications.collectAsState()
            val permitted = FreefallNotificationListener.isPermissionGranted(this)

            FreefallTheme(mode = snapshot.themeMode) {
                VirtualNotificationsScreen(
                    permitted = permitted,
                    items =
                        if (FreefallNotificationListener.locked(this)) {
                            items.map { item -> item.copy(actions = item.actions.filterNot { it.requiresAuthentication }) }
                        } else {
                            items
                        },
                    onOpen = { item ->
                        if (sessionDisplay() != null && FreefallNotificationListener.openNotification(item, this)) {
                            finish()
                        }
                    },
                    onAction = { item, index ->
                        sessionDisplay()?.let { FreefallNotificationListener.triggerAction(item, index, it) }
                    },
                    onDismiss = { item ->
                        if (sessionDisplay() != null) FreefallNotificationListener.dismiss(item)
                    },
                    onClearAll = {
                        if (sessionDisplay() != null) FreefallNotificationListener.dismissAll()
                    },
                    onClose = { finish() },
                )
            }
        }
    }

    override fun onResume() {
        super.onResume()
        if (sessionDisplay() == null) {
            finish()
            return
        }
        FreefallNotificationListener.refresh()
    }
}

@Composable
private fun VirtualNotificationsScreen(
    permitted: Boolean,
    items: List<NotificationItem>,
    onOpen: (NotificationItem) -> Unit,
    onAction: (NotificationItem, Int) -> Unit,
    onDismiss: (NotificationItem) -> Unit,
    onClearAll: () -> Unit,
    onClose: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val now = System.currentTimeMillis()
    Scaffold(
        containerColor = colors.background,
        topBar = {
            Row(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .statusBarsPadding()
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = "Notifications (${items.size})",
                    style = MaterialTheme.typography.titleLarge,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    if (permitted && items.any { it.clearable }) {
                        TextButton(onClick = onClearAll) { Text("Clear all") }
                    }
                    TextButton(onClick = onClose) { Text("Close") }
                }
            }
        },
    ) { innerPadding ->
        if (!permitted) {
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(innerPadding)
                        .navigationBarsPadding()
                        .padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterVertically),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Text("Notification access not enabled", style = MaterialTheme.typography.titleMedium)
                Text(
                    text =
                        "Open Freefall → Settings → Voice assistant → Notification access " +
                            "to let the virtual display read notifications.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = colors.onSurfaceVariant,
                )
                Button(onClick = onClose) { Text("Close") }
            }
        } else if (items.isEmpty()) {
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(innerPadding)
                        .navigationBarsPadding()
                        .padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterVertically),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Text("No active notifications", style = MaterialTheme.typography.titleMedium)
                Button(onClick = onClose) { Text("Close") }
            }
        } else {
            LazyColumn(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(innerPadding)
                        .navigationBarsPadding()
                        .padding(horizontal = 14.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                items(items, key = { it.key }) { item ->
                    Surface(
                        modifier = Modifier.fillMaxWidth(),
                        shape = MaterialTheme.shapes.medium,
                        color = colors.surfaceContainerLow,
                        border = BorderStroke(1.dp, colors.outlineVariant),
                    ) {
                        Column(
                            modifier = Modifier.padding(14.dp),
                            verticalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = item.appLabel,
                                    style = MaterialTheme.typography.labelMedium,
                                    color = colors.primary,
                                )
                                Text(
                                    text = FreefallNotificationListener.formatRelativeAge(item.postTime, now),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurfaceVariant,
                                )
                            }
                            if (item.title.isNotBlank()) {
                                Text(text = item.title, style = MaterialTheme.typography.titleMedium)
                            }
                            if (item.text.isNotBlank()) {
                                Text(
                                    text = item.text,
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = colors.onSurfaceVariant,
                                )
                            }
                            FlowRow(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                OutlinedButton(
                                    onClick = { onOpen(item) },
                                    modifier = Modifier.heightIn(min = 36.dp),
                                    border = BorderStroke(1.dp, colors.outlineVariant),
                                ) {
                                    Text("Open", style = MaterialTheme.typography.labelMedium)
                                }
                                item.actions.forEach { action ->
                                    OutlinedButton(
                                        onClick = { onAction(item, action.index) },
                                        modifier = Modifier.heightIn(min = 36.dp),
                                        border = BorderStroke(1.dp, colors.outlineVariant),
                                    ) {
                                        Text(action.title, style = MaterialTheme.typography.labelMedium)
                                    }
                                }
                                if (item.clearable) {
                                    TextButton(
                                        onClick = { onDismiss(item) },
                                        modifier = Modifier.heightIn(min = 36.dp),
                                    ) {
                                        Text("Dismiss", style = MaterialTheme.typography.labelMedium)
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
