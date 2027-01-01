package com.azazo1.synly.core

import uniffi.synly_core.FfiClientState

data class PinRequest(
    val requestId: String,
    val bootstrapShort: String,
    val bootstrapRandomart: String,
    val sessionShort: String,
    val sessionRandomart: String,
)

data class SynlyUiState(
    val state: FfiClientState? = null,
    val peerDeviceId: String? = null,
    val targetName: String? = null,
    val directEndpoint: String? = null,
    val pinRequest: PinRequest? = null,
    val lastMessage: String? = null,
    val lastReceivedText: String? = null,
    val lastReceivedImagePng: ByteArray? = null,
    val canSend: Boolean = false,
    val canReceive: Boolean = false,
) {
    // 地址只来自本次直连的 socket, 不能从候选列表或历史连接推断.
    val targetLabel: String? get() = targetName ?: directEndpoint

    internal val sendRecipient: String?
        get() = peerDeviceId?.takeIf { it.isNotBlank() && state == FfiClientState.CONNECTED && canSend }

    internal fun withConnectionState(next: FfiClientState) = copy(
        state = next,
        directEndpoint = when (next) {
            FfiClientState.CONNECTING, FfiClientState.RECONNECTING -> null
            FfiClientState.PAIRING, FfiClientState.CONNECTED -> directEndpoint
        },
    )
}
