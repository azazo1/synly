package com.azazo1.synly.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import com.azazo1.synly.core.PinRequest
import com.azazo1.synly.core.SynlyEngine

@Composable
internal fun PairingDialog(request: PinRequest, onCancel: () -> Unit) {
    var pin by remember(request.requestId) { mutableStateOf("") }
    var details by remember(request.requestId) { mutableStateOf(false) }
    fun submit() {
        if (pin.length == 6) SynlyEngine.submitPin(request.requestId, pin)
    }
    AlertDialog(
        onDismissRequest = onCancel,
        title = { Text("与电脑配对") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("请核对电脑上的指纹, 一致后再输入 PIN.")
                Text("本机 ${request.bootstrapShort}\n会话 ${request.sessionShort}", fontFamily = FontFamily.Monospace)
                OutlinedTextField(
                    value = pin,
                    onValueChange = { input -> pin = input.filter { it in '0'..'9' }.take(6) },
                    label = { Text("6 位 PIN") },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword, imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { submit() }),
                )
                TextButton(onClick = { details = !details }) { Text(if (details) "收起指纹图" else "查看指纹图") }
                if (details) {
                    Text("本机\n${request.bootstrapRandomart}\n会话\n${request.sessionRandomart}",
                        fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                }
            }
        },
        confirmButton = { Button(onClick = ::submit, enabled = pin.length == 6) { Text("配对") } },
        dismissButton = { TextButton(onClick = onCancel) { Text("取消") } },
    )
}
