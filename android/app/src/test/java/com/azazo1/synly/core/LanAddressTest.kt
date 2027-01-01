package com.azazo1.synly.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LanAddressTest {
    @Test
    fun directAndRelayTargetsCanCoexistButNeverShareOneConnection() {
        val server = RelayTarget("https://example.org/synly", "test-only-bearer-token")
        val direct = requireNotNull(parseLanAddress("192.168.0.3:4567"))
        val remote = server.host("12345678-1234-4234-8234-123456789abc")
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
