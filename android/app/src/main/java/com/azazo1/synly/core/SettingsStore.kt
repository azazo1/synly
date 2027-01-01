package com.azazo1.synly.core

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import uniffi.synly_core.FfiClipboardMode

const val DEFAULT_DEVICE_NAME = "Android 手机"

data class SynlySettings(
    val clipboardMode: FfiClipboardMode = FfiClipboardMode.BOTH,
    val mdnsEnabled: Boolean = true,
    val lndEnabled: Boolean = false,
    val lndServerUrl: String? = null,
    val lndBearerToken: String? = null,
    val lndDiscoveryDomain: String? = null,
    val maxClipboardBytes: Long = 100L * 1024 * 1024,
    val maxClipboardCacheBytes: Long = 512L * 1024 * 1024,
    val deviceName: String = DEFAULT_DEVICE_NAME,
    val autoReconnect: Boolean = true,
    val lastTarget: SynlyTarget? = null,
    val recentTargets: List<SynlyTarget> = emptyList(),
)

object SettingsStore {
    private const val PREFS = "synly_settings"
    private const val MAX_RECENT_TARGETS = 8

    fun load(context: Context): SynlySettings {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        SettingsMigrations.apply(prefs)
        val lastTarget = prefs.getString("last_target", null)?.let { raw ->
            runCatching { parseTarget(JSONObject(raw)) }.getOrNull()
        }
        val recentTargets = prefs.getString("recent_targets", null)?.let { raw ->
            runCatching {
                JSONArray(raw).let { array ->
                    (0 until array.length()).mapNotNull { index ->
                        array.optJSONObject(index)?.let(::parseTarget)
                    }
                }
            }.getOrDefault(emptyList())
        } ?: lastTarget?.takeIf { it.relay == null }?.let(::listOf).orEmpty()
        return SynlySettings(
            clipboardMode = parseMode(prefs.getString("clipboard_mode", null)),
            mdnsEnabled = prefs.getBoolean("mdns_enabled", true),
            lndEnabled = prefs.getBoolean(
                "lnd_enabled",
                prefs.getString("lnd_server_url", null) != null,
            ),
            lndServerUrl = prefs.getString("lnd_server_url", null)?.takeIf { it.isNotBlank() },
            lndBearerToken = prefs.getString("lnd_bearer_token", null)?.takeIf { it.isNotBlank() },
            lndDiscoveryDomain = prefs.getString("lnd_discovery_domain", null)?.takeIf { it.isNotBlank() },
            maxClipboardBytes = prefs.getLong("max_clipboard_bytes", 100L * 1024 * 1024),
            maxClipboardCacheBytes = prefs.getLong(
                "max_clipboard_cache_bytes",
                512L * 1024 * 1024,
            ),
            deviceName = prefs.getString("device_name", null) ?: DEFAULT_DEVICE_NAME,
            autoReconnect = prefs.getBoolean("auto_reconnect", true),
            lastTarget = lastTarget,
            recentTargets = recentTargets.filter { it.relay == null }.take(MAX_RECENT_TARGETS),
        )
    }

    // 编辑设置期间可能刚好完成配对, 不用页面打开时的旧快照覆盖连接记录.
    fun savePreferences(context: Context, settings: SynlySettings) {
        preferencesEditor(context, settings).apply()
        ClipboardCache.prune(context)
    }

    private fun preferencesEditor(context: Context, settings: SynlySettings) =
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putString("clipboard_mode", settings.clipboardMode.name)
            .putBoolean("mdns_enabled", settings.mdnsEnabled)
            .putBoolean("lnd_enabled", settings.lndEnabled)
            .putString("lnd_server_url", settings.lndServerUrl.orEmpty())
            .putString("lnd_bearer_token", settings.lndBearerToken.orEmpty())
            .putString("lnd_discovery_domain", settings.lndDiscoveryDomain.orEmpty())
            .putLong("max_clipboard_bytes", settings.maxClipboardBytes)
            .putLong("max_clipboard_cache_bytes", settings.maxClipboardCacheBytes)
            .putString("device_name", settings.deviceName)
            .putBoolean("auto_reconnect", settings.autoReconnect)

    fun save(context: Context, settings: SynlySettings) {
        val lastTarget = settings.lastTarget?.let(::targetJson)
        val recentTargets = JSONArray()
        settings.recentTargets
            .filter { it.relay == null }
            .distinct()
            .take(MAX_RECENT_TARGETS)
            .forEach { recentTargets.put(targetJson(it)) }
        preferencesEditor(context, settings)
            .putString("last_target", lastTarget?.toString().orEmpty())
            .putString("recent_targets", recentTargets.toString())
            .apply()
        ClipboardCache.prune(context)
    }

    private fun targetJson(target: SynlyTarget): JSONObject {
        target.relay?.let { relay ->
            return JSONObject()
                .put("relay_url", relay.serverUrl)
                .put("relay_group", relay.group)
                .put("relay_token", relay.bearerToken)
                .put("peer_device_id", target.peerDeviceId.orEmpty())
        }
        val addresses = JSONArray()
        target.addresses.forEach { addresses.put(it) }
        return JSONObject()
            .put("addresses", addresses)
            .put("port", target.port)
            .put("peer_device_id", target.peerDeviceId.orEmpty())
    }

    private fun parseTarget(obj: JSONObject): SynlyTarget? {
        if (obj.has("relay_url")) {
            return SynlyTarget(
                addresses = emptyList(), port = 0,
                peerDeviceId = obj.optString("peer_device_id").takeIf { it.isNotBlank() },
                relay = RelayTarget(obj.getString("relay_url"), obj.getString("relay_group"), obj.getString("relay_token")),
            )
        }
        val addresses = obj.optJSONArray("addresses") ?: JSONArray()
        val port = obj.optInt("port", 0)
        val parsedAddresses = (0 until addresses.length())
            .map { addresses.optString(it).trim() }
            .filter(String::isNotBlank)
        if (parsedAddresses.isEmpty() || port !in 1..65535) return null
        return SynlyTarget(
            addresses = parsedAddresses,
            port = port,
            peerDeviceId = obj.optString("peer_device_id").takeIf { it.isNotBlank() },
        )
    }

    private fun parseMode(raw: String?): FfiClipboardMode {
        return runCatching { FfiClipboardMode.valueOf(raw ?: return FfiClipboardMode.BOTH) }
            .getOrDefault(FfiClipboardMode.BOTH)
    }
}
