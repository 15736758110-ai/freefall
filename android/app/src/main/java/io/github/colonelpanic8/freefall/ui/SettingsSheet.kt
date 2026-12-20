@file:OptIn(ExperimentalMaterial3Api::class)

package io.github.colonelpanic8.freefall.ui

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.provider.Settings
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.RequiresApi
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import io.github.colonelpanic8.freefall.auth.ChatGptAccount
import io.github.colonelpanic8.freefall.control.ScreenControlStatus
import io.github.colonelpanic8.freefall.control.ScreenRouteStatus
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.OverlayRestMode
import io.github.colonelpanic8.freefall.data.SettingsSnapshot
import io.github.colonelpanic8.freefall.data.ThemeMode
import io.github.colonelpanic8.freefall.data.TtsMode

internal fun Context.openOverlayPermissionSettings() {
    try {
        startActivity(Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION, "package:$packageName".toUri()))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(this, "请在安卓设置中允许 Freefall 显示在其他应用上层。", Toast.LENGTH_LONG).show()
    }
}

internal fun Context.openAssistantSettings() {
    try {
        startActivity(Intent(Settings.ACTION_VOICE_INPUT_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        try {
            startActivity(Intent(Settings.ACTION_MANAGE_DEFAULT_APPS_SETTINGS))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, "打开安卓设置 → 应用 → 默认应用 → 数字助手应用。", Toast.LENGTH_LONG).show()
        }
    }
}

internal fun Context.openNotificationListenerSettings() {
    try {
        startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(this, "打开安卓设置 → 通知 → 通知读取、回复与控制。", Toast.LENGTH_LONG).show()
    }
}

internal fun Context.openBatteryOptimizationSettings() {
    try {
        startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        try {
            startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, "package:$packageName".toUri()))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, "请在安卓设置中将 Freefall 电池用量设为“不受限制”。", Toast.LENGTH_LONG).show()
        }
    }
}

private enum class SettingsPage {
    MAIN,
    VOICE_ASSISTANT,
}

@Composable
internal fun SettingsSheet(
    settings: SettingsSnapshot,
    account: ChatGptAccount?,
    screenControl: ScreenControlStatus,
    canDrawOverlay: Boolean,
    canReadNotifications: Boolean,
    ignoringBatteryOptimizations: Boolean,
    shizukuSupported: Boolean,
    virtualDisplaySupported: Boolean,
    onDismiss: () -> Unit,
    onEffortChange: (String) -> Unit,
    onPreferredRouteChange: (String) -> Unit,
    onVirtualDisplayChange: (Boolean) -> Unit,
    onAssistantHandsFreeChange: (Boolean) -> Unit,
    onAllowLockedChange: (Boolean) -> Unit,
    onNotificationSummaryChange: (Boolean) -> Unit,
    onRequestMicrophone: () -> Unit,
    microphoneGranted: Boolean,
    defaultAssistant: Boolean,
    onTtsModeChange: (TtsMode) -> Unit,
    onAssistantRetriggerInterruptChange: (Boolean) -> Unit,
    onRequestShizuku: () -> Unit,
    onOpenShizuku: () -> Unit,
    onRestartShizuku: () -> Unit,
    onRefreshRoutes: () -> Unit,
    onSavePortal: (Int, String) -> Unit,
    onFloatingPillChange: (Boolean) -> Unit,
    onRestModeChange: (OverlayRestMode) -> Unit,
    onTapFeedbackChange: (Boolean) -> Unit,
    onShowInkChange: (Boolean) -> Unit,
    onClearOnStopChange: (Boolean) -> Unit,
    onThemeModeChange: (ThemeMode) -> Unit,
    onSignOut: () -> Unit,
) {
    val context = LocalContext.current
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    var page by remember { mutableStateOf(SettingsPage.MAIN) }
    var portalPortText by remember(settings.portalPort) { mutableStateOf(settings.portalPort.toString()) }
    var portalTokenText by remember { mutableStateOf("") }
    var showPortalEditor by remember { mutableStateOf(false) }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surface,
        tonalElevation = 0.dp,
    ) {
        if (page == SettingsPage.VOICE_ASSISTANT) {
            VoiceAssistantSettingsPage(
                settings = settings,
                signedIn = account != null,
                screenControl = screenControl,
                defaultAssistant = defaultAssistant,
                microphoneGranted = microphoneGranted,
                onRequestShizuku = onRequestShizuku,
                onRequestMicrophone = onRequestMicrophone,
                onAllowLockedChange = onAllowLockedChange,
                onNotificationSummaryChange = onNotificationSummaryChange,
                canReadNotifications = canReadNotifications,
                ignoringBatteryOptimizations = ignoringBatteryOptimizations,
                virtualDisplaySupported = virtualDisplaySupported,
                onBack = { page = SettingsPage.MAIN },
                onDone = onDismiss,
                onAssistantHandsFreeChange = onAssistantHandsFreeChange,
                onTtsModeChange = onTtsModeChange,
                onAssistantRetriggerInterruptChange = onAssistantRetriggerInterruptChange,
            )
            return@ModalBottomSheet
        }

        Column(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 32.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text("设置", style = MaterialTheme.typography.titleLarge)
                TextButton(onClick = onDismiss) { Text("完成") }
            }

            // 1. Reasoning effort
            SectionLabel("推理强度", trailing = "从下一次会话起")
            SegmentedRow(
                options = FreefallSettings.EFFORTS.map { it to it },
                selected = settings.effort,
                onSelect = onEffortChange,
            )

            // 2. Screen control
            SectionLabel("屏幕控制")
            val primaryBackend = settings.backends.firstOrNull() ?: "shizuku"
            SegmentedRow(
                options = listOf("shizuku" to "优先 Shizuku", "portal" to "优先 Portal"),
                selected = primaryBackend,
                onSelect = onPreferredRouteChange,
            )

            if (virtualDisplaySupported) {
                BorderedCard {
                    SettingSwitchRow(
                        title = "虚拟显示（实验性）",
                        subtitle =
                            "通过 Shizuku 在离屏显示上运行你已登录的应用。锁屏使用在“语音助手”中控制。",
                        checked = settings.virtualDisplay,
                        onCheckedChange = onVirtualDisplayChange,
                    )
                }
            }

            // 2b. Voice Assistant (dedicated sub-page)
            SectionLabel("语音助手")
            val assistantSummary =
                buildList {
                    if (virtualDisplaySupported && settings.assistantHandsFree) add("免手操作虚拟显示")
                    if (settings.allowLockedAssistant) add("锁屏下允许使用")
                    if (canReadNotifications && settings.shareNotificationSummary) add("通知摘要已开启")
                    if (isEmpty()) add("手势与语音设置")
                }.joinToString(" · ")
            BorderedCard(
                modifier = Modifier.clickable { page = SettingsPage.VOICE_ASSISTANT },
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text("语音助手", style = MaterialTheme.typography.titleMedium)
                        Text(
                            assistantSummary,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Text(
                        text = "配置 ›",
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
            }

            BorderedCard {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    screenControl.routes.forEachIndexed { index, route ->
                        if (index > 0) HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        RouteStatusRow(route)
                    }
                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (shizukuSupported) {
                            OutlinedButton(
                                onClick = onRequestShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("允许 Shizuku", style = MaterialTheme.typography.labelLarge)
                            }
                            OutlinedButton(
                                onClick = onOpenShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("打开 Shizuku", style = MaterialTheme.typography.labelLarge)
                            }
                            OutlinedButton(
                                onClick = onRestartShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("重启", style = MaterialTheme.typography.labelLarge)
                            }
                        }
                        OutlinedButton(
                            onClick = { showPortalEditor = !showPortalEditor },
                            modifier = Modifier.heightIn(min = 40.dp),
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                        ) {
                            Text("Portal", style = MaterialTheme.typography.labelLarge)
                        }
                    }

                    if (showPortalEditor) {
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        Text(
                            "本地 Portal 服务器（127.0.0.1）",
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            OutlinedTextField(
                                value = portalPortText,
                                onValueChange = { portalPortText = it.filter(Char::isDigit).take(5) },
                                label = { Text("端口") },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                modifier = Modifier.weight(0.35f),
                            )
                            OutlinedTextField(
                                value = portalTokenText,
                                onValueChange = { portalTokenText = it },
                                label = { Text(if (settings.hasPortalToken) "更换令牌" else "Bearer 令牌") },
                                singleLine = true,
                                visualTransformation = PasswordVisualTransformation(),
                                modifier = Modifier.weight(0.65f),
                            )
                        }
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.End,
                        ) {
                            TextButton(onClick = onRefreshRoutes) { Text("测试") }
                            Button(
                                onClick = {
                                    val port = portalPortText.toIntOrNull()?.coerceIn(1, 65535) ?: settings.portalPort
                                    onSavePortal(port, portalTokenText)
                                    portalTokenText = ""
                                    showPortalEditor = false
                                    onRefreshRoutes()
                                },
                                modifier = Modifier.heightIn(min = 40.dp),
                            ) {
                                Text("保存 Portal")
                            }
                        }
                    }
                }
            }

            // 3. Overlay
            SectionLabel("Skydive 悬浮层")
            BorderedCard {
                Column {
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text("显示在其他应用上层", style = MaterialTheme.typography.titleMedium)
                            Text(
                                if (canDrawOverlay) "已授权 — 画笔与 HUD 胶囊已启用" else "画笔与 HUD 胶囊需要此权限",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (!canDrawOverlay && Build.VERSION.SDK_INT >= 26) {
                            TextButton(onClick = { context.openOverlayPermissionSettings() }) { Text("允许") }
                        } else {
                            LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                        }
                    }
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "悬浮 HUD 胶囊",
                        subtitle = "悬浮在应用上方、可拖动的精简控制条",
                        checked = settings.floatingPill,
                        onCheckedChange = onFloatingPillChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text("空闲时显示为", style = MaterialTheme.typography.titleMedium)
                            Text(
                                "胶囊在 4 秒无操作后的闲置样式",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Box(Modifier.fillMaxWidth(0.45f)) {
                            SegmentedRow(
                                options = listOf("BEAD" to "圆珠", "PILL" to "胶囊"),
                                selected = settings.restMode.name,
                                onSelect = { onRestModeChange(OverlayRestMode.valueOf(it)) },
                            )
                        }
                    }
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "显示 Skydive 的点击",
                        subtitle = "点击波纹与滑动轨迹动画",
                        checked = settings.tapFeedback,
                        onCheckedChange = onTapFeedbackChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "显示画笔标注",
                        subtitle = "隐藏墨迹与标注，但不清除内容",
                        checked = settings.showInk,
                        onCheckedChange = onShowInkChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "结束时清除画笔标注",
                        subtitle = "会话结束时移除笔迹",
                        checked = settings.clearOnStop,
                        onCheckedChange = onClearOnStopChange,
                    )
                }
            }

            // 4. Appearance
            SectionLabel("外观")
            SegmentedRow(
                options = listOf("SYSTEM" to "跟随系统", "LIGHT" to "浅色", "DARK" to "深色"),
                selected = settings.themeMode.name,
                onSelect = { onThemeModeChange(ThemeMode.valueOf(it)) },
            )

            // 5. Account
            if (account != null) {
                SectionLabel("账户")
                BorderedCard {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(account.description, style = MaterialTheme.typography.titleMedium)
                            Text(
                                "ChatGPT 订阅 · Skydive WebRTC",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        OutlinedButton(
                            onClick = onSignOut,
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.error),
                            colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                        ) {
                            Text("退出登录")
                        }
                    }
                }
            }
            Spacer(Modifier.height(8.dp))
        }
    }
}

@RequiresApi(37)
@Composable
private fun HeadsetPermissionRow() {
    val context = LocalContext.current
    val permission = Manifest.permission.BLUETOOTH_CONNECT

    fun allowed() = context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED
    var granted by remember { mutableStateOf(allowed()) }
    val request = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted = it }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { granted = allowed() }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text("蓝牙耳机", style = MaterialTheme.typography.titleMedium)
            Text(
                if (granted) {
                    "已允许附近设备，用于耳机语音指令。"
                } else {
                    "可选。允许附近设备以使用发起 Freefall 的耳机麦克风。"
                },
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        if (!granted) TextButton(onClick = { request.launch(permission) }) { Text("允许") }
    }
}

@Composable
private fun VoiceAssistantSettingsPage(
    settings: SettingsSnapshot,
    signedIn: Boolean,
    screenControl: ScreenControlStatus,
    defaultAssistant: Boolean,
    microphoneGranted: Boolean,
    onRequestShizuku: () -> Unit,
    onRequestMicrophone: () -> Unit,
    onAllowLockedChange: (Boolean) -> Unit,
    onNotificationSummaryChange: (Boolean) -> Unit,
    canReadNotifications: Boolean,
    ignoringBatteryOptimizations: Boolean,
    virtualDisplaySupported: Boolean,
    onBack: () -> Unit,
    onDone: () -> Unit,
    onAssistantHandsFreeChange: (Boolean) -> Unit,
    onTtsModeChange: (TtsMode) -> Unit,
    onAssistantRetriggerInterruptChange: (Boolean) -> Unit,
) {
    val context = LocalContext.current
    Column(
        modifier =
            Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 32.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            TextButton(onClick = onBack) { Text("‹ 设置") }
            Text("语音助手", style = MaterialTheme.typography.titleLarge, modifier = Modifier.weight(1f))
            TextButton(onClick = onDone) { Text("完成") }
        }

        SectionLabel("安装与授权")
        BorderedCard {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    if (signedIn) "已登录 ChatGPT" else "请在主界面登录 ChatGPT。",
                    style = MaterialTheme.typography.titleMedium,
                )
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("麦克风", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (microphoneGranted) "权限已授予" else "语音指令需要此权限",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    if (!microphoneGranted) TextButton(onClick = onRequestMicrophone) { Text("允许") }
                }
                if (Build.VERSION.SDK_INT >= 37) {
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    HeadsetPermissionRow()
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("Shizuku", style = MaterialTheme.typography.titleMedium)
                        Text(screenControl.shizukuAccess ?: "正在检查可用性…", style = MaterialTheme.typography.bodyMedium)
                    }
                    if (virtualDisplaySupported && !screenControl.shizukuReady) {
                        TextButton(onClick = onRequestShizuku) { Text("配置") }
                    }
                }
                Text("虚拟显示", style = MaterialTheme.typography.titleMedium)
                Text(
                    when {
                        !virtualDisplaySupported -> "需要 Android 13 及以上并安装 Shizuku。"
                        !screenControl.shizukuReady -> "启动 Shizuku 并允许 Freefall 连接。"
                        else -> screenControl.virtualDisplayStatus ?: "在开始会话时检查。"
                    },
                    style = MaterialTheme.typography.bodyMedium,
                )
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("数字助手", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (defaultAssistant) "Freefall 已是你的默认助手。" else "将 Freefall 选为助手手势应用。",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    TextButton(onClick = { context.openAssistantSettings() }) { Text("选择") }
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("通知访问", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (canReadNotifications) {
                                "已授权。打开虚拟通知列表会将其内容提供给 Skydive。"
                            } else {
                                "允许 Freefall 在虚拟显示上读取、打开和清除通知"
                            },
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (!canReadNotifications) {
                        TextButton(onClick = { context.openNotificationListenerSettings() }) { Text("允许") }
                    } else {
                        LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                    }
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("电池不受限制", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (ignoringBatteryOptimizations) {
                                "已启用豁免。可改善锁屏休眠后的重连。"
                            } else {
                                "电池豁免有助于 Freefall 从休眠中重连。"
                            },
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (!ignoringBatteryOptimizations) {
                        TextButton(onClick = { context.openBatteryOptimizationSettings() }) { Text("允许") }
                    } else {
                        LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                    }
                }
            }
        }

        // 2. Session & speech
        SectionLabel("启动与语音")
        BorderedCard {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                if (virtualDisplaySupported) {
                    SettingSwitchRow(
                        title = "免手操作虚拟显示",
                        subtitle =
                            "即使普通会话中关闭了麦克风和语音播报，启动时也一并开启。" +
                                "Skydive 在虚拟显示上看到应用列表。",
                        checked = settings.assistantHandsFree,
                        onCheckedChange = onAssistantHandsFreeChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "锁屏下允许使用",
                        subtitle =
                            "任何人唤起 Freefall 后，无需解锁即可使用你已登录的应用并听到回复。" +
                                "安卓可能点亮锁屏。对所有虚拟显示会话生效。",
                        checked = settings.allowLockedAssistant,
                        onCheckedChange = onAllowLockedChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "共享通知摘要",
                        subtitle =
                            "在已获通知访问权限时，每次虚拟会话开始时将最近最多 10 条通知发送给 Skydive，" +
                                "即使你从未打开该列表。",
                        checked = settings.shareNotificationSummary,
                        onCheckedChange = onNotificationSummaryChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                }
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text("普通会话中语音播报回复", style = MaterialTheme.typography.titleMedium)
                    Text(
                        "语音助手模式始终朗读回复。",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                SegmentedRow(
                    options = listOf("OFF" to "关闭", "LOCKED" to "锁屏时", "ALWAYS" to "始终"),
                    selected = settings.ttsMode.name,
                    onSelect = { onTtsModeChange(TtsMode.valueOf(it)) },
                )
            }
        }

        // 3. Interrupting
        SectionLabel("打断")
        BorderedCard {
            SettingSwitchRow(
                title = "助手手势打断",
                subtitle =
                    "用手势停止朗读与排队操作。打断后在同一显示上开始新对话。" +
                        "请等待“聆听”后再说话。",
                checked = settings.assistantRetriggerInterrupt,
                onCheckedChange = onAssistantRetriggerInterruptChange,
            )
        }
        Spacer(Modifier.height(8.dp))
    }
}

@Composable
internal fun SectionLabel(
    title: String,
    trailing: String? = null,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = title,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (trailing != null) {
            Text(
                text = trailing,
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
internal fun BorderedCard(
    modifier: Modifier = Modifier,
    content: @Composable () -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = MaterialTheme.shapes.medium,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        tonalElevation = 0.dp,
        shadowElevation = 0.dp,
    ) {
        Box(Modifier.padding(14.dp)) { content() }
    }
}

@Composable
private fun SettingSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .toggleable(value = checked, role = Role.Switch, onValueChange = onCheckedChange)
                .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(subtitle, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Switch(checked = checked, onCheckedChange = null)
    }
}

@Composable
private fun RouteStatusRow(route: ScreenRouteStatus) {
    val extra = LocalFreefallColors.current
    val (glyph, color) =
        when (route.health) {
            ScreenRouteStatus.Health.READY -> LeadGlyphKind.FILLED to MaterialTheme.colorScheme.primary
            ScreenRouteStatus.Health.SETUP_NEEDED -> LeadGlyphKind.RING to extra.amber
            ScreenRouteStatus.Health.ERROR -> LeadGlyphKind.FILLED to MaterialTheme.colorScheme.error
        }
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        LeadGlyph(glyph, color)
        Column(Modifier.weight(1f)) {
            Text(route.label, style = MaterialTheme.typography.titleMedium)
            Text(route.detail, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
internal fun SegmentedRow(
    options: List<Pair<String, String>>,
    selected: String,
    onSelect: (String) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(12.dp))
                .background(colors.surfaceContainerLowest)
                .border(1.dp, colors.outlineVariant, RoundedCornerShape(12.dp))
                .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        options.forEach { (value, label) ->
            val isSelected = value == selected
            Box(
                modifier =
                    Modifier
                        .weight(1f)
                        .heightIn(min = 36.dp)
                        .clip(RoundedCornerShape(9.dp))
                        .background(if (isSelected) colors.primaryContainer else colors.surfaceContainerLowest)
                        .clickable { onSelect(value) }
                        .padding(horizontal = 6.dp, vertical = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelMedium,
                    color = if (isSelected) colors.onPrimaryContainer else colors.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }
}
