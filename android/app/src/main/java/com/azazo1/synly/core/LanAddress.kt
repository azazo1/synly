package com.azazo1.synly.core

data class SynlyTarget(
    val addresses: List<String>,
    val port: Int,
    val peerDeviceId: String? = null,
    val relay: RelayTarget? = null,
)

data class RelayTarget(val serverUrl: String, val group: String, val bearerToken: String) {
    override fun toString() = "RelayTarget(group=$group)"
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
