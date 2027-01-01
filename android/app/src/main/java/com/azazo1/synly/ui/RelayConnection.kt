package com.azazo1.synly.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import com.azazo1.synly.core.RelayTarget
import com.azazo1.synly.core.SynlyTarget

@Composable
internal fun RelayConnection(last: RelayTarget?, idle: Boolean, connect: (SynlyTarget) -> Unit) {
    var expanded by rememberSaveable { mutableStateOf(false) }
    var url by rememberSaveable { mutableStateOf(last?.serverUrl.orEmpty()) }
    var group by rememberSaveable { mutableStateOf(last?.group.orEmpty()) }
    // Token 不写入界面状态快照, 更换服务器时也不自动带到新地址.
    var token by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton(onClick = { expanded = !expanded }, modifier = Modifier.fillMaxWidth()) {
            Text(if (expanded) "收起中转设置" else "通过中转跨网连接")
        }
        if (expanded) {
            Text(if (idle) "可使用手机流量, 只同步剪贴板和文件." else "请先断开当前连接再切换中转组.",
                style = MaterialTheme.typography.bodyMedium)
            OutlinedTextField(value = url, onValueChange = { url = it; token = ""; error = null },
                label = { Text("中转服务器 HTTPS 地址") }, singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri), modifier = Modifier.fillMaxWidth())
            OutlinedTextField(value = group, onValueChange = { group = it; error = null },
                label = { Text("组名") }, singleLine = true, modifier = Modifier.fillMaxWidth())
            OutlinedTextField(value = token, onValueChange = { token = it; error = null },
                label = { Text("Bearer Token") }, singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password), modifier = Modifier.fillMaxWidth())
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            Button(enabled = idle, onClick = {
                val server = url.trim().trimEnd('/')
                val uri = runCatching { java.net.URI(server) }.getOrNull()
                error = when {
                    uri == null || uri.scheme != "https" || uri.host == null || uri.rawUserInfo != null ||
                        uri.rawQuery != null || uri.rawFragment != null -> "请填写 HTTPS 服务地址, 如 https://example.com/synly"
                    !Regex("[a-zA-Z0-9_-]{1,64}").matches(group.trim()) -> "组名需为 1-64 位字母, 数字, - 或 _"
                    token.trim().length !in 16..512 -> "请填写服务端设置的 Bearer Token"
                    else -> null
                }
                if (error == null) {
                    connect(SynlyTarget(emptyList(), 0, relay = RelayTarget(server, group.trim(), token.trim())))
                    token = ""
                    expanded = false
                }
            }) { Text("连接中转组") }
        }
    }
}
