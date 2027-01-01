package com.azazo1.synly.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.azazo1.synly.core.SynlyEngine

@Composable
internal fun DiscoverySwitch(label: String, checked: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = 48.dp)
            .toggleable(value = checked, role = Role.Switch, onValueChange = onChange),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(label, Modifier.weight(1f))
        Switch(checked = checked, onCheckedChange = null)
    }
}

@Composable
internal fun DiscoverySettings(
    saved: DiscoveryDraft,
    draft: DiscoveryDraft,
    onEdit: (DiscoveryDraft) -> Unit,
    onSave: (DiscoveryDraft) -> Unit,
    header: @Composable () -> Unit = {},
) {
    val relay = saved.kind == DiscoveryKind.RELAY
    val value = draft.forSave(saved)
    val changed = draft != saved && value != saved
    val title = if (relay) "跨网中转" else "直连设备发现"
    SettingsGroup(title, summary = when {
        changed -> "有未保存的更改"
        !relay -> null
        saved.serverUrl.isBlank() -> "未配置"
        !saved.enabled -> "已关闭"
        else -> saved.serverUrl
    }) {
        val focus = LocalFocusManager.current
        var error by remember(draft) { mutableStateOf<String?>(null) }
        var confirmDisconnect by remember(saved) { mutableStateOf(false) }
        fun save() {
            focus.clearFocus()
            onSave(value)
        }
        Column(Modifier.padding(vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            header()
            DiscoverySwitch(if (relay) "发现中转主机" else "LND 发现", draft.enabled) {
                onEdit(draft.copy(enabled = it))
            }
            if (draft.enabled) {
                OutlinedTextField(
                    value = draft.serverUrl,
                    onValueChange = { onEdit(draft.editServer(it)) },
                    label = { Text(if (relay) "中转服务器地址 (HTTPS)" else "LND 服务器地址") },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                    modifier = Modifier.fillMaxWidth(),
                )
                key(saved, draft.serverUrl) {
                    TokenField(draft.token, if (relay) "中转 Bearer Token" else "LND Bearer Token") {
                        onEdit(draft.copy(token = it))
                    }
                }
                if (!relay) {
                    OutlinedTextField(
                        value = draft.domain,
                        onValueChange = { onEdit(draft.copy(domain = it)) },
                        label = { Text("LND Discovery Domain (可选)") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }
            if (relay) {
                Text(
                    if (draft.enabled) "中转主机和直连设备会一起显示在首页. 使用移动网络时会消耗流量."
                    else "关闭后保留本机凭据, 不影响直连.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End)) {
                if (changed) {
                    TextButton(onClick = { focus.clearFocus(); onEdit(saved) }) { Text("取消更改") }
                }
                OutlinedButton(enabled = changed, onClick = {
                    error = value.validationError()
                    if (error == null) {
                        if (relay && SynlyEngine.wouldDisconnectRelay(value.relayTarget(), value.enabled)) {
                            confirmDisconnect = true
                        } else save()
                    }
                }) { Text(if (relay) "保存中转设置" else "保存 LND 设置") }
            }
        }
        if (confirmDisconnect) {
            AlertDialog(
                onDismissRequest = { confirmDisconnect = false },
                title = { Text("断开当前中转连接?") },
                text = { Text("保存后会断开与当前电脑的连接.") },
                confirmButton = {
                    TextButton(onClick = { confirmDisconnect = false; save() }) { Text("保存并断开") }
                },
                dismissButton = { TextButton(onClick = { confirmDisconnect = false }) { Text("取消") } },
            )
        }
    }
}
