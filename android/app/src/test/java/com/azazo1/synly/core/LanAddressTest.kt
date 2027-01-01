package com.azazo1.synly.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.synly_core.FfiClientState
import uniffi.synly_core.FfiClipboardMode
import uniffi.synly_core.FfiDiscoveredPeer
import uniffi.synly_core.FfiDiscoverySource

class LanAddressTest {
    @Test
    fun discoveryKeepsAllAddressesButLabelsTheTargetByName() {
        val peer = FfiDiscoveredPeer(
            deviceName = "书房 Mac", instanceName = null, deviceId = "desktop",
            protocolVersion = 1u, clipboardMode = FfiClipboardMode.BOTH, port = 4567u,
            addresses = listOf("10.0.0.2", "192.168.0.3"), source = FfiDiscoverySource.MDNS,
        )
        val target = peer.toTarget()
        assertEquals(peer.addresses, target.addresses)
        assertEquals(peer.deviceName, target.displayName(null))
        assertEquals("MacBook", target.displayName("MacBook"))
        val unnamed = peer.copy(deviceName = "  ")
        assertNull(unnamed.toTarget().displayName(null))
        assertEquals(peer.deviceName, unnamed.toTarget(target.peerDeviceName).displayName(null))
    }

    @Test
    fun onlyTheCurrentDirectSocketCanSupplyAMissingName() {
        val initial = SynlyUiState(state = FfiClientState.CONNECTING)
        assertNull(initial.targetLabel)
        val endpoint = "192.168.0.3:4567"
        val direct = initial.copy(directEndpoint = endpoint)
        assertEquals(endpoint, direct.targetLabel)
        val pairing = direct.withConnectionState(FfiClientState.PAIRING)
        assertEquals(endpoint, pairing.targetLabel)
        assertEquals("MacBook", pairing.copy(targetName = "MacBook").targetLabel)
        assertNull(direct.withConnectionState(FfiClientState.CONNECTING).targetLabel)
        assertNull(pairing.withConnectionState(FfiClientState.RECONNECTING).targetLabel)
    }

    @Test
    fun directAndRelayTargetsCanCoexistButNeverShareOneConnection() {
        val server = RelayTarget("https://example.org/synly", "test-only-bearer-token")
        val direct = requireNotNull(parseLanAddress("192.168.0.3:4567"))
        val remote = server.host("12345678-1234-4234-8234-123456789abc", "Studio")
        assertNull(direct.displayName(null))
        assertEquals("Studio", remote.displayName(null))
        assertTrue(direct.selectableWith(server))
        assertTrue(remote.selectableWith(server))
        assertFalse(remote.copy(addresses = direct.addresses, port = direct.port).selectableWith(server))
        assertFalse(remote.copy(peerDeviceId = null).selectableWith(server))
        assertFalse(remote.selectableWith(null))
        assertFalse(remote.selectableWith(server.copy(serverUrl = "https://another.example.org")))
    }

    @Test
    fun acceptsPastedEndpointsAtBothPortLimits() {
        for (port in listOf(1, 65535)) {
            assertEquals(SynlyTarget(listOf("192.168.0.255"), port), parseLanAddress(" 192.168.0.255:$port\n"))
        }
    }

    @Test
    fun rejectsAmbiguousOrInvalidEndpointsBeforeConnecting() {
        listOf(
            "", "10.0.0.1", "10.0.0.1:0", "10.0.0.1:65536", "10.0.0.1:80:90",
            "10.0.0.1:+80", "10.0..1:80", "10.0.0.256:80", "10.00.0.1:80", "example.org:80",
        ).forEach { assertNull(it, parseLanAddress(it)) }
    }
}
