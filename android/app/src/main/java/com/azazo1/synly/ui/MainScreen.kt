package com.azazo1.synly.ui

import android.content.Intent
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.azazo1.synly.R
import com.azazo1.synly.core.SettingsStore
import com.azazo1.synly.core.SynlyEngine
import com.azazo1.synly.core.SynlyUiState
import com.azazo1.synly.service.ClipboardReadActivity
import com.azazo1.synly.service.ClipboardSendActivity
import com.azazo1.synly.service.ClipboardSyncService
import uniffi.synly_core.FfiClientState
import uniffi.synly_core.FfiClipboardMode

private enum class Page { HOME, DEVICES, SETTINGS, LOGS }

private val day = lightColorScheme(
    primary = Color(0xFF00695F), onPrimary = Color.White,
    primaryContainer = Color(0xFFC1F1E7), onPrimaryContainer = Color(0xFF003B34),
    surface = Color(0xFFF8FAF9), background = Color(0xFFF8FAF9),
    onSurface = Color(0xFF16201E), onSurfaceVariant = Color(0xFF435451),
)
private val night = darkColorScheme(
    primary = Color(0xFF80D7C8), onPrimary = Color(0xFF003731),
    primaryContainer = Color(0xFF004F47), onPrimaryContainer = Color(0xFFB0F4E8),
    surface = Color(0xFF101615), background = Color(0xFF101615),
    onSurface = Color(0xFFE1EBE8), onSurfaceVariant = Color(0xFFB9CAC6),
)

@Composable
fun MainScreen(ui: SynlyUiState) {
    val context = LocalContext.current
    var page by rememberSaveable { mutableStateOf(Page.HOME) }
    // 切换到设置页时保留草稿, 更换电脑时丢弃, 不写入系统状态快照.
    val textDraft = remember(ui.peerDeviceId) { TextDraft() }
    val back: () -> Unit = { page = if (page == Page.LOGS) Page.SETTINGS else Page.HOME }
    val disconnect: () -> Unit = {
        SynlyEngine.disconnect(context)
        ClipboardSyncService.stop(context)
        page = Page.HOME
    }
    BackHandler(enabled = page != Page.HOME, onBack = back)
    MaterialTheme(colorScheme = if (isSystemInDarkTheme()) night else day) {
        when (page) {
            Page.LOGS -> LogsScreen(onBack = back)
            Page.SETTINGS -> SettingsScreen(onBack = back, onOpenLogs = { page = Page.LOGS })
            Page.HOME, Page.DEVICES -> {
                val switching = page == Page.DEVICES
                SynlyPage(
                    title = if (switching) "切换设备" else "Synly",
                    onBack = if (switching) back else null,
                    actions = {
                        if (!switching) {
                            IconButton(onClick = { page = Page.SETTINGS }) {
                                Icon(Icons.Filled.Settings, contentDescription = "设置")
                            }
                        }
                    },
                ) {
                    when {
                        switching || ui.state == null -> DevicePicker(
                            switching = switching,
                            error = ui.lastMessage,
                            onSettings = { page = Page.SETTINGS },
                            onConnect = { target ->
                                if (SynlyEngine.connect(context.applicationContext, target)) {
                                    ClipboardSyncService.start(context)
                                    page = Page.HOME
                                }
                            },
                        )
                        ui.state == FfiClientState.CONNECTED -> ConnectedDevice(
                            ui = ui,
                            textDraft = textDraft,
                            onSwitch = { page = Page.DEVICES },
                            onDisconnect = disconnect,
                        )
                        else -> ConnectionProgress(ui, onCancel = disconnect)
                    }
                }
            }
        }
        ui.pinRequest?.let { request ->
            PairingDialog(request, onCancel = disconnect)
        }
    }
}

@Composable
private fun ConnectionProgress(ui: SynlyUiState, onCancel: () -> Unit) {
    Column(
        Modifier.fillMaxWidth().verticalScroll(rememberScrollState())
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
            .padding(horizontal = 20.dp, vertical = 32.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        ui.targetLabel?.let { Text(it, style = MaterialTheme.typography.headlineMedium) }
        LinearProgressIndicator(Modifier.fillMaxWidth())
        Text(when (ui.state) {
            FfiClientState.PAIRING -> "等待电脑确认配对"
            FfiClientState.RECONNECTING -> if (SynlyEngine.usesRelay()) "正在重连, 请检查电脑是否仍在中转监听"
                else "正在重连, 请检查电脑和手机是否在同一网络"
            else -> "正在连接"
        })
        OutlinedButton(onClick = onCancel) { Text("取消连接") }
        ui.lastMessage?.let { message ->
            var details by remember { mutableStateOf(false) }
            TextButton(onClick = { details = !details }) { Text(if (details) "收起详情" else "查看失败原因") }
            if (details) Text(message, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
private fun ConnectedDevice(
    ui: SynlyUiState,
    textDraft: TextDraft,
    onSwitch: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val context = LocalContext.current
    var menu by remember { mutableStateOf(false) }
    var mode by remember { mutableStateOf(SettingsStore.load(context).clipboardMode) }
    var editMode by remember { mutableStateOf(false) }
    Column(
        Modifier.fillMaxWidth().verticalScroll(rememberScrollState())
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom))
            .padding(horizontal = 20.dp, vertical = 16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                ui.targetLabel?.let { Text(it, style = MaterialTheme.typography.headlineMedium) }
                val connection = if (SynlyEngine.usesRelay()) "已通过中转连接" else "已直连"
                val status = when {
                    ui.canSend && ui.canReceive -> "$connection, 可发送和接收"
                    ui.canSend -> "$connection, 仅可发送"
                    ui.canReceive -> "$connection, 仅可接收"
                    else -> "$connection, 剪贴板同步暂停"
                }
                Text(status, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.bodyMedium)
            }
            Box {
                IconButton(onClick = { menu = true }) {
                    Icon(Icons.Filled.MoreVert, contentDescription = "管理连接")
                }
                DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                    DropdownMenuItem(text = { Text("切换设备") }, onClick = { menu = false; onSwitch() })
                    DropdownMenuItem(text = { Text("重新连接") }, onClick = {
                        menu = false
                        SynlyEngine.reconnect(context.applicationContext)
                    })
                    DropdownMenuItem(text = { Text("断开连接", color = MaterialTheme.colorScheme.error) }, onClick = {
                        menu = false
                        onDisconnect()
                    })
                }
            }
        }
        if (ui.canSend) {
            Column(Modifier.fillMaxWidth()) {
                Button(
                    onClick = { context.startActivity(Intent(context, ClipboardReadActivity::class.java)) },
                    modifier = Modifier.fillMaxWidth().heightIn(min = 56.dp),
                ) {
                    Text(stringResource(R.string.main_action_send_clipboard), style = MaterialTheme.typography.titleMedium)
                }
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceEvenly) {
                    TextButton(onClick = {
                        context.startActivity(Intent(context, ClipboardSendActivity::class.java)
                            .setAction(ClipboardSendActivity.ACTION_PICK_FILE))
                    }) { Text(stringResource(R.string.main_action_pick_file)) }
                    TextButton(onClick = {
                        context.startActivity(Intent(context, ClipboardSendActivity::class.java)
                            .setAction(ClipboardSendActivity.ACTION_CAPTURE_PHOTO))
                    }) { Text(stringResource(R.string.main_action_capture_photo)) }
                }
            }
            ui.sendRecipient?.let { peer -> TextSender(peer, textDraft) }
        } else {
            Text(when (mode) {
                FfiClipboardMode.OFF -> "本机已关闭剪贴板同步. 修改同步方向即可恢复."
                FfiClipboardMode.RECEIVE -> if (ui.canReceive) "电脑复制的内容会写入本机剪贴板. 如需发送, 请修改同步方向."
                    else "本机仅接收, 请在电脑端开启发送."
                else -> "电脑未开启接收, 请检查电脑端的剪贴板同步方向."
            }, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        HorizontalDivider()
        SettingRow("同步方向", mode.label(), onClick = { editMode = true })
        ui.lastReceivedText?.let { text ->
            var visible by remember(text) { mutableStateOf(false) }
            Column {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text("最近收到", Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                    TextButton(onClick = { visible = !visible }) { Text(if (visible) "隐藏" else "显示内容") }
                }
                if (visible) Text(text)
            }
        }
    }
    if (editMode) {
        DirectionDialog(mode, onDismiss = { editMode = false }) {
            mode = it
            SynlyEngine.updateClipboardMode(context, it)
            editMode = false
        }
    }
}
