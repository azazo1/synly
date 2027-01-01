package com.azazo1.synly.ui

import android.content.Intent
import android.net.Uri
import android.os.PowerManager
import android.provider.Settings
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.filled.KeyboardArrowUp
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.azazo1.synly.core.SettingsStore
import com.azazo1.synly.core.SynlyEngine
import com.azazo1.synly.core.SynlySettings
import uniffi.synly_core.FfiClipboardMode

@Composable
internal fun SettingRow(title: String, value: String? = null, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clickable(role = Role.Button, onClick = onClick)
            .heightIn(min = 56.dp).padding(vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.titleMedium)
            if (value != null) Text(value, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, contentDescription = null)
    }
}

@Composable
internal fun SettingsGroup(title: String, summary: String? = null, content: @Composable () -> Unit) {
    var expanded by rememberSaveable { mutableStateOf(false) }
    Column {
        Row(
            Modifier.fillMaxWidth().clickable(role = Role.Button, onClickLabel = if (expanded) "收起" else "展开") {
                expanded = !expanded
            }.heightIn(min = 56.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(title, style = MaterialTheme.typography.titleMedium)
                if (summary != null && !expanded) {
                    Text(summary, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            Icon(if (expanded) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown, contentDescription = null)
        }
        if (expanded) content()
    }
}

internal fun FfiClipboardMode.label() = when (this) {
    FfiClipboardMode.BOTH -> "双向同步"
    FfiClipboardMode.SEND -> "仅发送到电脑"
    FfiClipboardMode.RECEIVE -> "仅从电脑接收"
    FfiClipboardMode.OFF -> "关闭同步"
}

@Composable
internal fun DirectionDialog(mode: FfiClipboardMode, onDismiss: () -> Unit, onSelect: (FfiClipboardMode) -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("剪贴板同步方向") },
        text = {
            Column(Modifier.selectableGroup().verticalScroll(rememberScrollState())) {
                FfiClipboardMode.entries.reversed().forEach { option ->
                    Row(
                        Modifier.fillMaxWidth().selectable(option == mode, role = Role.RadioButton, onClick = { onSelect(option) })
                            .heightIn(min = 52.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        RadioButton(selected = option == mode, onClick = null)
                        Text(option.label())
                    }
                }
                Text("手机不会自动读取剪贴板. 发送时请点首页或通知栏的发送操作.",
                    style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("取消") } },
    )
}

@Composable
internal fun SyncPreferences(settings: SynlySettings, onChange: (SynlySettings) -> Unit) {
    val context = LocalContext.current
    var editName by rememberSaveable { mutableStateOf(false) }
    var editMode by rememberSaveable { mutableStateOf(false) }
    Column {
        SettingRow("本机名称", settings.deviceName) { editName = true }
        SettingRow("同步方向", settings.clipboardMode.label()) { editMode = true }
        BackgroundSetting()
    }
    if (editName) {
        var name by rememberSaveable { mutableStateOf(settings.deviceName) }
        AlertDialog(
            onDismissRequest = { editName = false },
            title = { Text("本机名称") },
            text = {
                OutlinedTextField(value = name, onValueChange = { name = it }, singleLine = true,
                    label = { Text("电脑上显示的名称") }, supportingText = { Text("修改后会重新连接") })
            },
            confirmButton = {
                TextButton(enabled = name.isNotBlank(), onClick = {
                    SynlyEngine.applyDeviceName(context.applicationContext, name)
                    onChange(SettingsStore.load(context))
                    editName = false
                }) { Text("保存") }
            },
            dismissButton = { TextButton(onClick = { editName = false }) { Text("取消") } },
        )
    }
    if (editMode) {
        DirectionDialog(settings.clipboardMode, onDismiss = { editMode = false }) {
            SynlyEngine.updateClipboardMode(context, it)
            onChange(SettingsStore.load(context))
            editMode = false
        }
    }
}

@Composable
private fun BackgroundSetting() {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    var exempt by remember { mutableStateOf(false) }
    var failed by remember { mutableStateOf(false) }
    DisposableEffect(owner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                exempt = context.getSystemService(PowerManager::class.java)?.isIgnoringBatteryOptimizations(context.packageName) == true
            }
        }
        owner.lifecycle.addObserver(observer)
        onDispose { owner.lifecycle.removeObserver(observer) }
    }
    SettingRow("后台运行", when {
        failed -> "请在系统设置中调整电池优化"
        exempt -> "已忽略电池优化"
        else -> "后台经常断开时, 可关闭电池优化"
    }) {
        val intent = if (exempt) Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)
        else Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:${context.packageName}"))
        failed = runCatching { context.startActivity(intent) }.isFailure
    }
}
