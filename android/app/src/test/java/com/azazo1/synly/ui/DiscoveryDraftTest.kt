package com.azazo1.synly.ui

import com.azazo1.synly.core.RelayTarget
import com.azazo1.synly.core.SynlySettings
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DiscoveryDraftTest {
    private val settings = SynlySettings(
        lndEnabled = true,
        lndServerUrl = "http://lan.example.org",
        lndBearerToken = "test-lnd-token",
        lndDiscoveryDomain = "home",
        relayEnabled = true,
        relayProfile = RelayTarget("https://relay.example.org", "test-only-relay-token"),
    )

    @Test
    fun changingServersNeverReusesThePreviousTokenAndDisablingKeepsSavedCredentials() {
        for (saved in listOf(DiscoveryDraft.lnd(settings), DiscoveryDraft.relay(settings))) {
            val changed = saved.editServer("https://other.example.org")
            assertTrue(changed.token.isEmpty())
            assertNotNull(changed.forSave(saved).validationError())
            val disabled = changed.copy(enabled = false).forSave(saved)
            assertEquals(saved.copy(enabled = false), disabled)
            assertNull(disabled.validationError())
        }
    }

    @Test
    fun savingLndOnlyAppliesItsOwnValidatedFields() {
        val saved = DiscoveryDraft.lnd(settings)
        val draft = saved.editServer(" http://lan.example.org/service/ ").copy(token = " new-token ", domain = " ")
        val value = draft.forSave(saved)
        assertNull(value.validationError())
        assertNotNull(value.copy(serverUrl = "https://example.org/v1").validationError())
        assertEquals(
            settings.copy(lndServerUrl = "http://lan.example.org/service", lndBearerToken = "new-token", lndDiscoveryDomain = null),
            value.applyLnd(settings),
        )
    }

    @Test
    fun relayRequiresHttpsEvenWhenLndAcceptsHttp() {
        val saved = DiscoveryDraft.relay(settings)
        assertNotNull(saved.copy(serverUrl = "http://relay.example.org").validationError())
        assertNull(saved.validationError())
        assertEquals(settings.relayProfile, saved.relayTarget())
    }
}
