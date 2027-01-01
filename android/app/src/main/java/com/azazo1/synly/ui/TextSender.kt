package com.azazo1.synly.ui

import android.widget.Toast
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import com.azazo1.synly.R
import com.azazo1.synly.core.ClipboardPayload
import com.azazo1.synly.core.SynlyEngine
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal class TextDraft {
    var text by mutableStateOf("")
    private var sending by mutableStateOf(false)
    val ready: Boolean get() = !sending && text.isNotBlank()

    suspend fun submit(enqueue: suspend (ClipboardPayload) -> Boolean): Boolean {
        if (!ready) return false
        val message = text
        sending = true
        try {
            val queued = enqueue(ClipboardPayload(text = message))
            if (queued && text == message) text = ""
            return queued
        } finally {
            sending = false
        }
    }
}

@Composable
internal fun TextSender(peerId: String, draft: TextDraft) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    fun send() {
        scope.launch {
            val queued = draft.submit { payload ->
                withContext(Dispatchers.IO) {
                    SynlyEngine.sendClipboard(payload, expectedPeerId = peerId)
                }
            }
            val feedback = if (queued) R.string.send_text_queued else R.string.send_text_failed
            Toast.makeText(context, feedback, Toast.LENGTH_SHORT).show()
        }
    }

    OutlinedTextField(
        value = draft.text,
        onValueChange = { draft.text = it },
        label = { Text(stringResource(R.string.main_text_label)) },
        minLines = 3,
        maxLines = 6,
        modifier = Modifier.fillMaxWidth(),
        trailingIcon = {
            TextButton(onClick = ::send, enabled = draft.ready) {
                Text(stringResource(R.string.main_action_send_text))
            }
        },
    )
}
