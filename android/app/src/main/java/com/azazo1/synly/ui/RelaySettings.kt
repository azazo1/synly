package com.azazo1.synly.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import com.azazo1.synly.core.RelayTarget
import com.azazo1.synly.core.SynlyEngine
import com.azazo1.synly.core.SynlySettings

@Composable
internal fun RelaySettings(settings: SynlySettings, onSave: (RelayTarget?, Boolean) -> Unit) {
    val saved = settings.relayProfile
    var editing by remember { mutableStateOf(false) }
    SettingRow("跨网中转", when {
        saved == null -> "未配置"
        !settings.relayEnabled -> "已关闭"
        else -> saved.serverUrl
    }) { editing = true }
    if (!editing) return

    var enabled by remember { mutableStateOf(saved == null || settings.relayEnabled) }
    var url by remember { mutableStateOf(saved?.serverUrl.orEmpty()) }
    // 不把 Token 放入可恢复的界面状态, 更换服务器后必须重新填写.
    var token by remember { mutableStateOf(saved?.bearerToken.orEmpty()) }
    var error by remember { mutableStateOf<String?>(null) }
    val endpoint = if (enabled) RelayTarget(url.trim().trimEnd('/'), token.trim()) else saved
    val disconnect = SynlyEngine.usesRelay() && (!enabled || endpoint != saved)
    AlertDialog(
        onDismissRequest = { editing = false },
        title = { Text("跨网中转") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text("发现中转主机", Modifier.weight(1f))
                    Switch(checked = enabled, onCheckedChange = { enabled = it; error = null })
                }
                if (enabled) {
                    OutlinedTextField(
                        value = url,
                        onValueChange = { if (url != it) token = ""; url = it; error = null },
                        label = { Text("HTTPS 服务器地址") },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = token,
                        onValueChange = { token = it; error = null },
                        label = { Text("Bearer Token") },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                        visualTransformation = PasswordVisualTransformation(),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                Text(when {
                    disconnect -> "保存会断开当前中转连接."
                    enabled -> "首页同时查找直连和中转设备. 选择中转主机后可通过流量同步剪贴板和文件."
                    else -> "关闭后保留本机凭据, 不影响直连."
                }, style = MaterialTheme.typography.bodyMedium)
            }
        },
        confirmButton = {
            TextButton(onClick = {
                error = if (enabled) endpoint?.validationError() else null
                if (error == null) {
                    onSave(endpoint, enabled)
                    editing = false
                }
            }) { Text(if (disconnect) "保存并断开" else "保存") }
        },
        dismissButton = { TextButton(onClick = { editing = false }) { Text("取消") } },
    )
}
