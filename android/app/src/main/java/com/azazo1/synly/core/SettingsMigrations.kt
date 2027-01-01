package com.azazo1.synly.core

import android.content.SharedPreferences

// 独立的设置版本迁移, 旧局域网端点与剪贴板设置保持原样.
internal object SettingsMigrations {
    private const val VERSION = 4
    fun apply(prefs: SharedPreferences) {
        val previous = prefs.getInt("schema_version", 0)
        require(previous <= VERSION) { "设置版本高于当前应用支持版本" }
        if (previous < VERSION) {
            val editor = prefs.edit()
            editor.remove("bluetooth_enabled").remove("clipboard_path")
            val last = prefs.getString("last_target", null)
            if (!last.isNullOrBlank()) {
                val target = runCatching { org.json.JSONObject(last) }.getOrNull()
                editor.putString("last_target", ConfigBackupMigrations.lanTarget(target)?.toString().orEmpty())
            }
            val recent = prefs.getString("recent_targets", null)
            if (!recent.isNullOrBlank()) {
                val array = runCatching { org.json.JSONArray(recent) }.getOrNull()
                if (array != null) editor.putString("recent_targets", ConfigBackupMigrations.lanTargets(array).toString())
            }
            check(editor.putInt("schema_version", VERSION).commit()) { "无法保存设置迁移版本" }
        }
    }
}
