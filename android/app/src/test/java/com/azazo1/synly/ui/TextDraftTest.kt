package com.azazo1.synly.ui

import com.azazo1.synly.core.ClipboardPayload
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TextDraftTest {
    @Test
    fun submitPreservesMultilineTextAndOnlyClearsTheSubmittedDraft() = runBlocking {
        val draft = TextDraft()
        draft.text = " \n "
        assertFalse(draft.submit { error("空白内容不能提交") })

        val message = "  第一行\n第二行  "
        draft.text = message
        assertFalse(draft.submit { false })
        assertEquals(message, draft.text)
        assertTrue(draft.submit { payload ->
            assertEquals(ClipboardPayload(text = message), payload)
            assertFalse(draft.ready)
            draft.text = "下一条"
            true
        })
        assertEquals("下一条", draft.text)
        assertTrue(draft.submit { true })
        assertTrue(draft.text.isEmpty())
    }
}
