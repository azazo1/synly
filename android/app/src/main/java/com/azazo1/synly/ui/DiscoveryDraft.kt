package com.azazo1.synly.ui

import com.azazo1.synly.core.RelayTarget
import com.azazo1.synly.core.SynlySettings
import java.net.URI
import uniffi.synly_core.relayConfigError

internal enum class DiscoveryKind { LND, RELAY }

// 草稿独立于已生效的设置, 保存其他偏好时不会把未编辑完的凭据一起写入.
internal data class DiscoveryDraft(
    val kind: DiscoveryKind,
    val enabled: Boolean,
    val serverUrl: String,
    val token: String,
    val domain: String = "",
) {
    override fun toString() = "DiscoveryDraft($kind, 已隐藏)"

    fun editServer(url: String) = if (url == serverUrl) this else copy(serverUrl = url, token = "")

    // 关闭发现只保存开关, 不删除原来的凭据, 也不提交被隐藏的输入.
    fun forSave(saved: DiscoveryDraft) = if (!enabled) saved.copy(enabled = false) else copy(
        serverUrl = serverUrl.trim().trimEnd('/'), token = token.trim(), domain = domain.trim(),
    )

    fun validationError(): String? {
        if (!enabled) return null
        if (kind == DiscoveryKind.RELAY) return relayConfigError(RelayTarget(serverUrl, token).toFfi())
        val uri = runCatching { URI(serverUrl) }.getOrNull()
        return when {
            uri == null || uri.scheme?.lowercase() !in listOf("http", "https") || uri.host == null ||
                uri.rawQuery != null || uri.rawFragment != null || uri.port == 0 || uri.port > 65535 ->
                "请填写有效的 HTTP 或 HTTPS 服务器地址"
            uri.path.endsWith("/v1") -> "LND 服务器地址末尾不需要 /v1"
            token.isBlank() -> "请填写 LND Bearer Token"
            else -> null
        }
    }

    fun applyLnd(settings: SynlySettings) = settings.copy(
        lndEnabled = enabled,
        lndServerUrl = serverUrl.ifBlank { null },
        lndBearerToken = token.ifBlank { null },
        lndDiscoveryDomain = domain.ifBlank { null },
    )

    fun relayTarget() = if (serverUrl.isBlank()) null else RelayTarget(serverUrl, token)

    companion object {
        fun lnd(settings: SynlySettings) = DiscoveryDraft(
            DiscoveryKind.LND, settings.lndEnabled, settings.lndServerUrl.orEmpty(),
            settings.lndBearerToken.orEmpty(), settings.lndDiscoveryDomain.orEmpty(),
        )

        fun relay(settings: SynlySettings) = DiscoveryDraft(
            DiscoveryKind.RELAY, settings.relayEnabled, settings.relayProfile?.serverUrl.orEmpty(),
            settings.relayProfile?.bearerToken.orEmpty(),
        )
    }
}
