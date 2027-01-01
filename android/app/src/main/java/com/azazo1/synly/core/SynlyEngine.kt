package com.azazo1.synly.core

import android.content.Context
import android.util.Log
import com.azazo1.synly.SynlyApplication
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import uniffi.synly_core.FfiClientConfig
import uniffi.synly_core.FfiClientEvent
import uniffi.synly_core.FfiClientHandle
import uniffi.synly_core.FfiClientListener
import uniffi.synly_core.FfiClientState
import uniffi.synly_core.FfiClientTarget
import uniffi.synly_core.FfiRelayConfig
import uniffi.synly_core.FfiClipboardFile
import uniffi.synly_core.FfiClipboardMode
import uniffi.synly_core.FfiDiscoveryConfig
import uniffi.synly_core.FfiDiscoveredPeer
import uniffi.synly_core.FfiLogListener
import uniffi.synly_core.browseDevices
import uniffi.synly_core.browseRelayHosts
import uniffi.synly_core.initTracing
import uniffi.synly_core.startClient

object SynlyEngine {
    private const val TAG = "Synly"

    @Volatile
    private var handle: FfiClientHandle? = null

    @Volatile
    private var initialized = false

    @Volatile
    private var currentTarget: SynlyTarget? = null

    fun usesRelay(): Boolean = currentTarget?.relay != null

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    private val _uiState = MutableStateFlow(SynlyUiState())
    val uiState: StateFlow<SynlyUiState> = _uiState

    val logs: StateFlow<List<LogEntry>> = SynlyLog.entries

    private val logListener = object : FfiLogListener {
        override fun log(level: String, target: String, message: String) {
            val priority = when (level.lowercase()) {
                "error" -> Log.ERROR
                "warn" -> Log.WARN
                "debug" -> Log.DEBUG
                "trace" -> Log.VERBOSE
                else -> Log.INFO
            }
            Log.println(priority, "$TAG/$target", message)
            SynlyLog.append(level, "$TAG/$target", message)
        }
    }

    private var clientGeneration = 0L
    private var stopping: Job? = null

    private fun listener(generation: Long) = object : FfiClientListener {
        override fun onEvent(event: FfiClientEvent) {
            synchronized(SynlyEngine) {
                if (clientGeneration == generation) handleEvent(event, generation)
            }
        }
    }

    // 与回调使用同一把锁. 新客户端只接收自己的代次, 旧句柄先撤销再停止.
    private fun retireClient() {
        clientGeneration += 1
        val previous = handle
        handle = null
        currentTarget = null
        // FFI stop 等待任务退出, 不可持有回调锁调用, 否则最后一个回调可能相互等待.
        if (previous != null) stopping = scope.launch {
            runCatching { previous.stop() }.onFailure { SynlyLog.w(TAG, "停止旧客户端失败", it) }
        }
    }

    fun init(context: Context) {
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            runCatching { initTracing(logListener) }
                .onFailure { SynlyLog.w(TAG, "初始化 tracing 失败", it) }
            initialized = true
        }
    }

    @Synchronized
    fun start(context: Context, allowAutoReconnect: Boolean = true) {
        val settings = SettingsStore.load(context)
        val target = settings.lastTarget ?: run {
            SynlyLog.i(TAG, "尚无目标设备, 等待用户连接")
            return
        }
        if (allowAutoReconnect && !settings.autoReconnect) {
            SynlyLog.i(TAG, "自动重连已关闭, 跳过上次目标设备")
            return
        }
        if (target == currentTarget) {
            SynlyLog.i(TAG, "目标设备未变化, 忽略重复连接请求")
            return
        }
        retireClient()
        val generation = clientGeneration
        currentTarget = target
        _uiState.value = SynlyUiState(
            state = FfiClientState.CONNECTING,
            targetName = targetName(context, target),
        )
        // 切换目标时等旧会话彻底停止. 等待期间不持有引擎锁, 允许继续取消或改选.
        val barrier = stopping
        scope.launch {
            barrier?.join()
            synchronized(SynlyEngine) {
                if (clientGeneration == generation) runCatching { startInternal(context, target, generation) }
                    .onFailure { error ->
                        retireClient()
                        clearUiState()
                        SynlyLog.e(TAG, "准备客户端配置失败", error)
                        publishMessage(error.message ?: "准备客户端配置失败")
                    }
            }
        }
    }

    @Synchronized
    fun applyDeviceName(context: Context, newName: String): String {
        val name = newName.trim()
        val settings = SettingsStore.load(context)
        val identityName = IdentityStore.getDeviceName(context)
        val effectiveName = if (name.isEmpty()) identityName ?: DEFAULT_DEVICE_NAME else name
        if (settings.deviceName != effectiveName) {
            SettingsStore.save(context, settings.copy(deviceName = effectiveName))
        }
        if (currentTarget != null && effectiveName != identityName) {
            restartClient(context, requireAutoReconnect = false)
        }
        return effectiveName
    }

    private fun startInternal(context: Context, target: SynlyTarget, generation: Long) {
        val settings = SettingsStore.load(context)
        val identity = IdentityStore.getOrCreate(context)
        val trusted = TrustedDeviceStore.list(context)
        val config = FfiClientConfig(
            device = identity,
            trustedDevices = trusted,
            maxMetaLen = 20u * 1024u * 1024u,
            maxFrameDataLen = 128u * 1024u * 1024u,
            maxClipboardBinaryLen = settings.maxClipboardBytes.toUInt(),
            clipboardMode = settings.clipboardMode,
            instanceName = null,
            requestTrust = true,
            discovery = discoveryConfig(settings),
        )
        val ffiTarget = FfiClientTarget(
            relay = target.relay?.let { FfiRelayConfig(it.serverUrl, it.bearerToken) },
            addresses = target.addresses,
            port = target.port.toUShort(),
            peerDeviceId = target.peerDeviceId,
        )
        runCatching {
            handle = startClient(config, ffiTarget, listener(generation))
            SynlyLog.i(TAG, "客户端已启动: ${_uiState.value.targetName ?: "未知设备"}")
        }.onFailure { error ->
            retireClient()
            SynlyLog.e(TAG, "启动客户端失败", error)
            clearUiState()
            _uiState.update { it.copy(lastMessage = error.message ?: "启动客户端失败") }
        }
    }

    @Synchronized
    fun stop() {
        retireClient()
        clearUiState()
    }

    @Synchronized
    fun disconnect(context: Context) {
        retireClient()
        val settings = SettingsStore.load(context).copy(lastTarget = null)
        SettingsStore.save(context, settings)
        clearUiState()
    }

    fun reloadConfiguration(context: Context) {
        restartClient(context, requireAutoReconnect = true)
    }

    fun reconnect(context: Context) {
        restartClient(context, requireAutoReconnect = false)
    }

    @Synchronized
    private fun restartClient(context: Context, requireAutoReconnect: Boolean) {
        retireClient()
        clearUiState()
        val settings = SettingsStore.load(context)
        if (settings.lastTarget == null || (requireAutoReconnect && !settings.autoReconnect)) {
            clearUiState()
            return
        }
        start(context, allowAutoReconnect = requireAutoReconnect)
    }

    private fun clearUiState() {
        _uiState.value = SynlyUiState()
    }

    @Synchronized
    fun submitPin(requestId: String, pin: String) {
        if (_uiState.value.pinRequest?.requestId != requestId) return
        runCatching { handle?.submitPin(pin) }
            .onSuccess { _uiState.update { it.copy(pinRequest = null) } }
            .onFailure { SynlyLog.e(TAG, "提交 PIN 失败", it) }
    }

    @Synchronized
    fun updateClipboardMode(context: Context, mode: FfiClipboardMode) {
        SettingsStore.save(context, SettingsStore.load(context).copy(clipboardMode = mode))
        runCatching { handle?.setClipboardMode(mode) }
            .onFailure { SynlyLog.e(TAG, "更新剪贴板模式失败", it) }
    }

    fun sendClipboard(payload: ClipboardPayload, expectedPeerId: String? = null): Boolean {
        if (payload.isEmpty()) return false
        // 在切换设备的同一把锁下确认收件设备并取得句柄, 不把旧草稿发到新连接.
        val client = synchronized(this) {
            val recipient = _uiState.value.sendRecipient ?: return false
            if (expectedPeerId != null && expectedPeerId != recipient) return false
            handle ?: return false
        }
        return runCatching {
            val files = payload.files.map { FfiClipboardFile(it.name, it.bytes) }
            client.sendClipboard(payload.text, payload.html, payload.imagePng, files)
        }.onFailure { SynlyLog.e(TAG, "发送剪贴板失败", it) }.isSuccess
    }

    fun canSend(): Boolean = _uiState.value.sendRecipient != null

    fun publishMessage(message: String) {
        _uiState.update { it.copy(lastMessage = message) }
    }

    fun refreshTrustedDevices(context: Context) {
        runCatching {
            handle?.updateTrustedDevices(TrustedDeviceStore.list(context))
        }.onFailure { SynlyLog.e(TAG, "更新可信设备失败", it) }
    }

    fun buildVersion(): String =
        runCatching { uniffi.synly_core.buildVersion() }.getOrDefault("unknown")

    fun browseDevices(context: Context, timeoutMs: Long): List<FfiDiscoveredPeer> {
        val settings = SettingsStore.load(context)
        return browseDevices(discoveryConfig(settings), timeoutMs.toULong())
    }

    fun discoverRelay(relay: RelayTarget) = browseRelayHosts(FfiRelayConfig(relay.serverUrl, relay.bearerToken))

    fun wouldDisconnectRelay(relay: RelayTarget?, enabled: Boolean): Boolean {
        val active = currentTarget?.relay ?: return false
        return !enabled || active != relay
    }

    @Synchronized
    fun configureRelay(context: Context, relay: RelayTarget?, enabled: Boolean): Boolean {
        SettingsStore.saveRelay(context, relay, enabled)
        if (wouldDisconnectRelay(relay, enabled)) {
            stop()
            return true
        }
        return false
    }

    private fun discoveryConfig(settings: SynlySettings): FfiDiscoveryConfig {
        val lndServerUrl = if (settings.lndEnabled) settings.lndServerUrl else null
        val lndBearerToken = if (settings.lndEnabled) settings.lndBearerToken else null
        return FfiDiscoveryConfig(
            mdnsEnabled = settings.mdnsEnabled,
            lndServerUrl = lndServerUrl,
            lndBearerToken = lndBearerToken,
            lndDiscoveryDomain = if (settings.lndEnabled) settings.lndDiscoveryDomain else null,
        )
    }

    @Synchronized
    fun connect(context: Context, target: SynlyTarget): Boolean {
        val settings = SettingsStore.load(context)
        if (!target.selectableWith(settings.relayProfile.takeIf { settings.relayEnabled })) {
            publishMessage("目标设备不可用, 请重新查找")
            return false
        }
        SettingsStore.save(context, settings.copy(lastTarget = target))
        start(context, allowAutoReconnect = false)
        return currentTarget == target
    }

    fun targetName(context: Context, target: SynlyTarget): String? {
        val trustedName = target.peerDeviceId
            ?.let { id ->
                TrustedDeviceStore.list(context).firstOrNull { it.deviceId == id }?.deviceName
            }
        return target.displayName(trustedName)
    }

    private fun rememberConnectedAddress(event: FfiClientEvent.Connected) {
        val context = SynlyApplication.instance ?: return
        val settings = SettingsStore.load(context)
        val target = settings.lastTarget ?: return
        if (target != currentTarget) return
        if (target.relay != null) return
        val remoteDeviceId = event.remote.deviceId
        if (target.peerDeviceId != null && target.peerDeviceId != remoteDeviceId) return
        val normalized = event.remoteAddress?.trim()?.takeIf { it.isNotEmpty() } ?: return
        val effectivePort = event.remotePort?.toInt()?.takeIf { it in 1..65535 } ?: return
        val addresses = buildList {
            add(normalized)
            target.addresses.forEach { candidate ->
                if (candidate != normalized) add(candidate)
            }
        }
        val updatedTarget = target.copy(
            addresses = addresses,
            port = effectivePort,
            peerDeviceId = remoteDeviceId,
            peerDeviceName = event.remote.deviceName.takeIf(String::isNotBlank) ?: target.peerDeviceName,
        )
        val recentTargets = buildList {
            add(updatedTarget)
            settings.recentTargets.forEach { recent ->
                val sameDevice = recent.peerDeviceId == remoteDeviceId ||
                    (recent.peerDeviceId == null && recent.port == target.port &&
                        recent.addresses.any { it in target.addresses })
                if (!sameDevice) add(recent)
            }
        }
        SettingsStore.save(context, settings.copy(lastTarget = updatedTarget, recentTargets = recentTargets))
        currentTarget = updatedTarget
        SynlyLog.i(TAG, "已记忆最近成功对侧: $normalized:$effectivePort")
    }

    private fun handleEvent(event: FfiClientEvent, generation: Long) {
        if (handle == null && currentTarget == null) return
        when (event) {
            is FfiClientEvent.StateChanged -> {
                _uiState.update { it.withConnectionState(event.state) }
            }

            is FfiClientEvent.DirectSocketConnected -> {
                _uiState.update { it.copy(directEndpoint = event.endpoint) }
            }

            is FfiClientEvent.PinRequired -> {
                _uiState.update {
                    it.copy(
                        pinRequest = PinRequest(
                            requestId = event.requestId,
                            bootstrapShort = event.bootstrapShort,
                            bootstrapRandomart = event.bootstrapRandomart,
                            sessionShort = event.sessionShort,
                            sessionRandomart = event.sessionRandomart,
                        ),
                    )
                }
            }

            is FfiClientEvent.Connected -> {
                rememberConnectedAddress(event)
                _uiState.update {
                    it.copy(
                        state = FfiClientState.CONNECTED,
                        peerDeviceId = event.remote.deviceId,
                        targetName = event.remote.deviceName.takeIf(String::isNotBlank) ?: it.targetName,
                        pinRequest = null,
                        lastMessage = null,
                        canSend = event.clientToHost,
                        canReceive = event.hostToClient,
                    )
                }
            }

            is FfiClientEvent.ClipboardDirectionsChanged -> {
                _uiState.update { it.copy(canSend = event.clientToHost, canReceive = event.hostToClient) }
            }

            is FfiClientEvent.ClipboardReceived -> {
                val payload = ClipboardPayload(
                    text = event.text,
                    html = event.html,
                    imagePng = event.imagePng,
                    files = event.files.map { ClipboardFile(it.name, it.bytes) },
                )
                val context = SynlyApplication.instance
                val deliveryHandle = handle
                // 文件缓存与系统剪贴板写入离开 FFI 回调线程, 控制和收包继续运行.
                scope.launch {
                    val current = synchronized(SynlyEngine) { clientGeneration == generation && handle === deliveryHandle && _uiState.value.canReceive }
                    if (!current) {
                        event.deliveryId?.let { id -> runCatching { deliveryHandle?.confirmClipboard(id, false) } }
                        return@launch
                    }
                    val applied = context != null && runCatching {
                        ClipboardWriter.applyRemote(context, payload, strict = event.deliveryId != null)
                    }.onFailure { SynlyLog.w(TAG, "应用远端剪贴板失败", it) }.getOrDefault(false)
                    event.deliveryId?.let { id ->
                        runCatching { deliveryHandle?.confirmClipboard(id, applied) }
                            .onFailure { SynlyLog.w(TAG, "发送剪贴板应用回执失败", it) }
                    }
                    synchronized(SynlyEngine) {
                        if (applied && clientGeneration == generation && handle === deliveryHandle) _uiState.update {
                            it.copy(
                                lastReceivedText = event.text?.take(200),
                                lastReceivedImagePng = event.imagePng,
                            )
                        }
                    }
                }
            }

            is FfiClientEvent.TrustEstablished -> {
                val context = SynlyApplication.instance
                if (context != null) {
                    TrustedDeviceStore.add(context, event.device)
                    runCatching {
                        handle?.updateTrustedDevices(TrustedDeviceStore.list(context))
                    }
                }
            }

            is FfiClientEvent.Disconnected -> {
                _uiState.update {
                    it.withConnectionState(FfiClientState.RECONNECTING).copy(
                        lastMessage = event.message,
                        pinRequest = null,
                        canSend = false,
                        canReceive = false,
                    )
                }
            }

            is FfiClientEvent.PairingFailed -> {
                // core 在配对终止后不再自动重连, 同时撤销旧回调与排队交付.
                retireClient()
                clearUiState()
                publishMessage(event.message)
            }
        }
    }
}
