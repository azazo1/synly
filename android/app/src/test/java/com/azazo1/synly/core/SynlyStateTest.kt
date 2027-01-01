package com.azazo1.synly.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.synly_core.FfiClientState

class SynlyStateTest {
    @Test
    fun onlyAConnectedPeerWithSendPermissionCanReceiveDrafts() {
        val connected = SynlyUiState(state = FfiClientState.CONNECTED, peerDeviceId = "desktop", canSend = true)
        assertEquals("desktop", connected.sendRecipient)
        assertNull(connected.copy(canSend = false, canReceive = true).sendRecipient)
        assertNull(connected.copy(peerDeviceId = null).sendRecipient)
        assertNull(connected.copy(state = null).sendRecipient)
        for (state in listOf(FfiClientState.CONNECTING, FfiClientState.PAIRING, FfiClientState.RECONNECTING)) {
            assertNull(connected.withConnectionState(state).sendRecipient)
        }
    }
}
