package com.azazo1.synly.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.azazo1.synly.core.SettingsStore
import com.azazo1.synly.core.SynlyEngine
import com.azazo1.synly.core.SynlyTarget
import com.azazo1.synly.core.parseLanAddress
import com.azazo1.synly.core.toTarget
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.synly_core.FfiDiscoveredPeer
import uniffi.synly_core.FfiRelayHost

@Composable
internal fun DevicePicker(
    switching: Boolean,
    error: String?,
    onSettings: () -> Unit,
    onConnect: (SynlyTarget) -> Unit,
) {
    val context = LocalContext.current.applicationContext
    val settings = remember { SettingsStore.load(context) }
    val direct = settings.mdnsEnabled || (settings.lndEnabled && !settings.lndServerUrl.isNullOrBlank())
    val relay = settings.relayProfile?.takeIf { settings.relayEnabled }
    val discovery = direct || relay != null
    val active = settings.lastTarget?.takeIf { switching }
    val recent = remember(settings) {
        settings.recentTargets.filterNot { switching && it == settings.lastTarget }
            .associateWith { SynlyEngine.targetName(context, it).orEmpty() }
    }
    var peers by remember { mutableStateOf<List<FfiDiscoveredPeer>>(emptyList()) }
    var attempt by remember { mutableIntStateOf(0) }
    var directScanning by remember { mutableStateOf(direct) }
    var relayScanning by remember { mutableStateOf(relay != null) }
    var relayHosts by remember { mutableStateOf<List<FfiRelayHost>>(emptyList()) }
    var relayError by remember { mutableStateOf<String?>(null) }
    val scanning = directScanning || relayScanning
    var scanError by remember { mutableStateOf<String?>(null) }
    var manual by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(attempt) {
        if (!direct) return@LaunchedEffect
        directScanning = true
        scanError = null
        val result = withContext(Dispatchers.IO) {
            runCatching { SynlyEngine.browseDevices(context, 3000) }
        }
        peers = result.getOrElse {
            scanError = it.message ?: "请检查网络连接"
            emptyList()
        }.filter { peer ->
            peer.addresses.isNotEmpty() && peer.port.toInt() > 0 &&
                !(active?.relay == null && active?.peerDeviceId == peer.deviceId)
        }.distinctBy { it.deviceId to it.port }
        directScanning = false
    }
    // 两路独立返回, 中转超时不阻塞本地设备, 扫描不建立同步会话.
    LaunchedEffect(attempt) {
        if (relay == null) return@LaunchedEffect
        relayScanning = true
        relayError = null
        val result = withContext(Dispatchers.IO) { runCatching { SynlyEngine.discoverRelay(relay) } }
        relayHosts = result.getOrElse {
            relayError = it.message ?: "请检查中转设置"
            emptyList()
        }.filterNot { active?.relay == relay && active.peerDeviceId == it.deviceId }
        relayScanning = false
    }

    // 扫描完成后原位更新历史设备的地址, 不移动正在点击的目标.
    val liveTargets = recent.keys.associateWith { target ->
        val matches = peers.filter { it.deviceId == target.peerDeviceId }
        matches.firstOrNull { it.port.toInt() == target.port } ?: matches.singleOrNull()
    }
    val others = peers.filterNot { it in liveTargets.values }
    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(start = 20.dp, end = 20.dp, bottom = 24.dp)) {
        if (!switching) {
            item {
                Text("连接电脑", Modifier.padding(top = 16.dp, bottom = 8.dp), style = MaterialTheme.typography.headlineMedium)
            }
        }
        if (error != null) item { Text(error, Modifier.padding(top = 12.dp), color = MaterialTheme.colorScheme.error) }
        if (recent.isNotEmpty()) {
            item { Text("最近连接", Modifier.padding(top = 20.dp, bottom = 8.dp), style = MaterialTheme.typography.titleMedium) }
            recent.forEach { (target, label) ->
                val live = liveTargets[target]?.toTarget(target.peerDeviceName)
                item {
                    DeviceRow(live ?: target, onConnect, name = live?.peerDeviceName ?: label)
                }
            }
            item { HorizontalDivider() }
        }
        item {
            Row(Modifier.fillMaxWidth().padding(top = 16.dp).heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(when {
                    scanning -> "正在查找设备"
                    recent.isNotEmpty() -> "其他设备"
                    else -> "可用设备"
                }, Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                if (discovery && !scanning && (recent.isNotEmpty() || others.isNotEmpty() || relayHosts.isNotEmpty())) {
                    TextButton(onClick = { attempt++ }) { Text("重新查找") }
                }
            }
            if (scanning) LinearProgressIndicator(Modifier.fillMaxWidth())
            scanError?.let { Text("直连发现失败: $it", color = MaterialTheme.colorScheme.error) }
            relayError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            if (!discovery) {
                TextButton(onClick = onSettings) { Text("在设置中开启设备发现") }
            } else if (!scanning && others.isEmpty() && relayHosts.isEmpty()) {
                if (scanError == null && relayError == null) {
                    Text("未发现其他设备, 请确认电脑已开始监听.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (recent.isEmpty()) {
                    Button(onClick = { attempt++ }, modifier = Modifier.fillMaxWidth().padding(top = 16.dp)) { Text("重新查找") }
                }
            }
        }
        items(others, key = { "${it.deviceId}:${it.port}" }) { peer ->
            DeviceRow(peer.toTarget(), onConnect)
        }
        if (relay != null) {
            items(relayHosts, key = { "relay:${it.deviceId}" }) { host ->
                DeviceRow(relay.host(host.deviceId, host.deviceName), onConnect, compatible = host.compatible)
            }
        }
        item {
            TextButton(onClick = { manual = true }) { Text("手动输入直连地址") }
        }
        item { BottomInset() }
    }
    if (manual) ManualAddressDialog(onDismiss = { manual = false }, onConnect = onConnect)
}

@Composable
private fun DeviceRow(
    target: SynlyTarget,
    onConnect: (SynlyTarget) -> Unit,
    name: String = target.peerDeviceName.orEmpty(),
    compatible: Boolean = true,
) {
    val transport = if (target.relay != null) "中转" else "直连"
    val detail = target.peerDeviceId?.let { "$transport / ${it.take(8)}" } ?: "$transport / 端口 ${target.port}"
    Row(
        Modifier.fillMaxWidth().clickable(enabled = compatible, role = Role.Button, onClickLabel = "连接") { onConnect(target) }
            .heightIn(min = 68.dp).padding(vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Text(name.ifBlank { detail }, style = MaterialTheme.typography.titleMedium)
            if (name.isNotBlank() && name != detail) {
                Text(detail, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        Text(if (compatible) "连接" else "版本不兼容", color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.labelLarge)
    }
}

@Composable
private fun ManualAddressDialog(onDismiss: () -> Unit, onConnect: (SynlyTarget) -> Unit) {
    var address by rememberSaveable { mutableStateOf("") }
    var invalid by rememberSaveable { mutableStateOf(false) }
    fun submit() {
        val target = parseLanAddress(address)
        if (target == null) invalid = true else {
            onDismiss()
            onConnect(target)
        }
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("手动连接") },
        text = {
            OutlinedTextField(
                value = address,
                onValueChange = { address = it; invalid = false },
                label = { Text("电脑 IPv4 地址和端口") },
                placeholder = { Text("192.168.1.10:12345") },
                singleLine = true,
                isError = invalid,
                supportingText = { if (invalid) Text("格式为 IPv4:端口, 端口范围 1-65535") },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(onGo = { submit() }),
            )
        },
        confirmButton = { Button(onClick = ::submit) { Text("连接") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("取消") } },
    )
}
