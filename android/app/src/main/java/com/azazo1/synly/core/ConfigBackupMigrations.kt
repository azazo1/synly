package com.azazo1.synly.core

import org.json.JSONObject

// 导入格式版本独立于应用版本和本机 SharedPreferences schema.
internal object ConfigBackupMigrations {
    const val VERSION = 4
    fun apply(root: JSONObject) {
        val previous = root.optInt("version", 0)
        require(previous in 1..VERSION) { "不支持的配置备份版本" }
        if (previous < VERSION) {
            root.optJSONObject("settings")?.let { settings ->
                settings.remove("bluetooth_enabled")
                settings.remove("clipboard_path")
                settings.optJSONObject("last_target")?.let { settings.put("last_target", lanTarget(it) ?: JSONObject.NULL) }
                settings.optJSONArray("recent_targets")?.let { settings.put("recent_targets", lanTargets(it)) }
            }
            root.put("version", VERSION)
        }
    }

    fun lanTarget(target: JSONObject?): JSONObject? {
        if (target == null) return null
        val legacy = target.remove("bluetooth_address")
        if (legacy is String && legacy.isNotBlank() && target.optInt("port", 0) == 0) return null
        return target
    }

    fun lanTargets(array: org.json.JSONArray): org.json.JSONArray {
        val result = org.json.JSONArray()
        for (i in 0 until array.length()) lanTarget(array.optJSONObject(i))?.let { result.put(it) }
        return result
    }
}
