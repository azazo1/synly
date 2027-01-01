package com.azazo1.synly

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.OnBackPressedCallback
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.azazo1.synly.core.SettingsStore
import com.azazo1.synly.core.SynlyEngine
import com.azazo1.synly.service.ClipboardSyncService
import com.azazo1.synly.ui.MainScreen
import uniffi.synly_core.FfiClientState

class MainActivity : ComponentActivity() {
    private val notificationPermissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        // 三键区域由页面绘制纯色背景, 不再叠加系统的灰色遮罩.
        window.isNavigationBarContrastEnforced = false
        SynlyEngine.init(applicationContext)
        val settings = SettingsStore.load(applicationContext)
        if (settings.autoReconnect && settings.lastTarget != null) {
            ClipboardSyncService.start(this)
        }
        onBackPressedDispatcher.addCallback(
            this,
            object : OnBackPressedCallback(true) {
                override fun handleOnBackPressed() {
                    if (SynlyEngine.uiState.value.state != null) {
                        moveTaskToBack(true)
                    } else {
                        finish()
                    }
                }
            },
        )
        setContent {
            val ui by SynlyEngine.uiState.collectAsStateWithLifecycle()
            LaunchedEffect(ui.state) {
                if (ui.state == FfiClientState.CONNECTED) requestNotificationPermissionIfNeeded()
            }
            MainScreen(ui)
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        val preferences = getPreferences(MODE_PRIVATE)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            !preferences.getBoolean("notification_requested", false) &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            preferences.edit().putBoolean("notification_requested", true).apply()
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }
}
