package com.azazo1.synly.core

import uniffi.synly_core.FfiDiscoveredPeer
import uniffi.synly_core.FfiRelayConfig

internal fun FfiDiscoveredPeer.toTarget(cachedName: String? = null) = SynlyTarget(
    addresses, port.toInt(), deviceId, peerDeviceName = deviceName.takeIf(String::isNotBlank) ?: cachedName,
)

data class SynlyTarget(
    val addresses: List<String>,
    val port: Int,
    val peerDeviceId: String? = null,
    val relay: RelayTarget? = null,
    // 缓存的设备名仅供展示, 不参与设备身份验证.
    val peerDeviceName: String? = null,
) {
    internal fun displayName(trustedName: String?): String? =
        trustedName?.takeIf(String::isNotBlank) ?: peerDeviceName?.takeIf(String::isNotBlank)

    // 设备列表可能来自上一次刷新. 直连始终独立, 中转只接受当前服务器发现的具体主机.
    internal fun selectableWith(profile: RelayTarget?): Boolean = if (relay == null) {
        addresses.isNotEmpty() && port in 1..65535
    } else {
        relay == profile && !peerDeviceId.isNullOrBlank() && addresses.isEmpty() && port == 0
    }
}

data class RelayTarget(val serverUrl: String, val bearerToken: String) {
    override fun toString() = "RelayTarget(已隐藏)"

    fun host(deviceId: String, deviceName: String? = null) =
        SynlyTarget(emptyList(), 0, deviceId, this, deviceName?.takeIf(String::isNotBlank))

    internal fun toFfi() = FfiRelayConfig(serverUrl, bearerToken)
}

// 局域网直连仅接收 IPv4, 在保存目标并启动服务前完成校验.
internal fun parseLanAddress(input: String): SynlyTarget? {
    val endpoint = input.trim().split(':')
    if (endpoint.size != 2) return null
    val (host, portText) = endpoint
    val parts = host.split('.')
    if (parts.size != 4 || parts.any { !it.isDecimal(3) || it.toInt() > 255 }) return null
    if (!portText.isDecimal(5)) return null
    val port = portText.toInt().takeIf { it in 1..65535 } ?: return null
    return SynlyTarget(listOf(host), port)
}

private fun String.isDecimal(maxDigits: Int) = length in 1..maxDigits &&
    (length == 1 || first() != '0') && all { it in '0'..'9' }
