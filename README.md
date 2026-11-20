# Synly

Synly 是一个支持局域网和系统已配对蓝牙设备连接的跨平台同步应用. 默认启动 Slint GUI, 可在系统托盘后台运行, 并在当前连接中动态调整剪贴板, 音频和输入方向. 角色和对端等影响会话边界的设置会自动安全断开并重连.

Synly 支持 Windows, macOS 和 Linux. 剪贴板同步包含文件传输, 可在三大桌面平台使用. 音频运行时目前支持 Windows 和 macOS. 输入同步目前支持 Windows 和 macOS.

## 主要功能

- Slint 主窗口和原生系统托盘.
- 状态, 设备, 输入, 安全, 设置, 日志和 About 页面.
- mDNS 与 LND 设备发现聚合.
- Android 剪贴板客户端支持 mDNS/LND 发现, 已配对蓝牙设备选择和附近设备权限请求.
- 局域网未信任设备使用 bootstrap 指纹, SPAKE2 PIN 和临时 mTLS 完成配对.
- Windows/macOS/Android 的安全 RFCOMM 后端源码已接入, 蓝牙首次连接使用明确的应用身份授权, 不要求第二组 PIN.
- 同一设备可绑定局域网和蓝牙为一个逻辑会话, 输入与剪贴板独立选择允许路径; 音频仅使用局域网 UDP.
- 可信设备使用身份公钥和长期 mTLS 免 PIN 重连.
- 剪贴板同步支持文本, RTF, HTML, 图片和受大小限制的文件.
- 音频支持单向 send 和 receive. 发布包播放使用 SDL2 并随附运行库; 源码日常构建默认仍是平台原生播放.
- 输入支持单向 send 和 receive, 包含边缘切换和重置输入流热键, 以及面向光标捕获游戏的光标模式(相对增量注入, 支持手动开关与自动检测).
- 重置输入流热键在控制中或空闲时按下都会丢弃当前输入子流并重建连接, 重建后移动到屏幕边缘即可继续控制.
- 剪贴板, 音频和输入模式使用 protocol 22 capability generation 热协商.
- 角色, 对侧和监听端口变化会自动重建会话.
- host 支持多设备同时接入: 剪贴板在多会话间广播并防回音防洪流, 音频/输入由单一活跃会话承载, 活跃会话断开后自动提升已信任设备, UI 支持会话列表, 逐个断开与手动切换活跃会话.
- 输入设置提供"接受控制时保持系统清醒"选项 (默认开启): 本机接受远程控制期间阻止空闲休眠与熄屏, 与控制方向为发送控制或关闭时无关. 用户实际空闲时会周期性声明一次活动以对抗 MDM/组策略强制熄屏, 用户正在操作时不注入任何事件; 控制结束后恢复系统默认电源策略.
- 单实例运行, 锁与数据目录绑定. 重复启动会激活已有窗口.
- 支持关闭到托盘, 启动隐藏, 恢复上次会话和登录启动. macOS 可选择隐藏窗口时是否同时隐藏 Dock 图标.
- 安装版支持自动更新, 下载后校验 SHA256, 由平台安装器整目录替换程序文件.
- 隐藏窗口收到配对请求时显示不含 PIN 的系统通知, 点击后恢复对应 modal.
- 窗口尺寸会持久化并在下次启动时恢复.
- tracing 同时输出到终端, 日志文件和 GUI 环形日志缓冲区, 日志级别可实时调整. 主程序与 Windows 输入服务/代理统一按日和 1 MiB 大小轮转, 每类最多 5 个文件, 自动清理超过 14 天的归档. 详见 [日志保留与清理](docs/logging.md).

## 安全顺序

局域网未信任设备在 PIN 之前交换一次性 bootstrap 公钥和主动方声明的 device_name. 双方核对 bootstrap 指纹和会话 randomart 后, 使用 PIN 完成 SPAKE2. 设备身份和能力信息只在临时 mTLS 建立后传输, bootstrap 阶段的名称仅用于提示并会在认证后重新校验.

固定 PIN 只保存在当前进程内存中. PIN, 密钥, PAKE 数据和剪贴板内容不会写入 tracing 日志.

可信设备可保存对侧身份公钥和 TLS 根证书. 撤销当前对侧信任会立即断开连接, 后续可信重连会被拒绝.

## 蓝牙连接

蓝牙接入使用经典 RFCOMM, 不使用 BLE GATT. Windows/macOS 桌面端和 Android 客户端的后端与 UI 已接入源码; Windows/Android 构建, Android 绑定生成和真实设备互通尚未验证, 当前进度见 [蓝牙设计与验证范围](docs/bluetooth.md).

1. 先在系统蓝牙设置完成设备配对, 在桌面 host 开启 Synly 蓝牙接入.
2. 桌面设备页选择已配对蓝牙, 或在 Android 首页刷新蓝牙设备. Android 使用时请求附近设备权限; 查询到 Synly 服务后才能选择连接.
3. 首次连接核对应用身份指纹并明确授权, 可选择保存信任. 系统配对记录, 名称与地址不会自动建立 Synly 信任.
4. 在输入和剪贴板设置分别选择自动, 蓝牙优先, 仅局域网或仅蓝牙. 策略取双方交集, 没有允许路径时暂停该功能. 输入切换后按重置热键确认, 再移动到边缘重新激活.

蓝牙主控制可添加经过同一身份认证和会话绑定的局域网副承载. 音频只在实际在线的局域网路径可用. 主控制断开时重建会话, 不承诺无感接管或固定输入延迟. Linux 暂不提供蓝牙后端, Android 不提供桌面输入和音频能力.

## 构建

Rust 版本需要满足 Slint 1.17.1 的要求. 当前开发基线使用 Rust 1.97.1.

```shell
just dist
```

隔离调试 (数据目录和日志都在 `target/synly-debug/`):

```shell
just debug
```

自动更新测试构建 (版本注入为 `v0.0.0`, 产物名追加 `-fake`):

```shell
just fake-dist
```

日常 `cargo run` 显示 `dev-build`. `just dist` 通过 `scripts/build-version.sh` 计算 git 版本并注入二进制.

发布产物位于 `dist/`. 可用 `SYNLY_DATA_DIR` 和 `SYNLY_LOG_FILE` 覆盖数据目录与主日志路径.

### GitHub 发布

发布工作流在 branch, pull request, tag 和手动触发上编译, 打包并上传 Actions artifact. 仅 tag 或手动指定已有 tag 时创建 GitHub Release. Linux 上传 x86_64 与 aarch64 的 `-setup.tar.gz` 安装包, Windows 上传 `-setup.exe` 安装器, macOS 上传 Intel 和 Apple Silicon 的 app dmg, Android 上传 arm64 APK. 非 release 产物用 `build_version` 命名.

创建版本时先提交 `docs/changelog/VERSION.md`, 再创建 annotated tag:

```shell
git tag -a "v0.1.0" --cleanup=verbatim -F "docs/changelog/0.1.0.md"
git push origin main --follow-tags
```

也可以在 GitHub Actions 手动填写已有 tag. 留空时只运行构建并上传 Actions artifact, 不创建 Release.

正式发布 Android 签名 APK 前, 在仓库 secrets 中设置 `SYNLY_ANDROID_KEYSTORE_BASE64`, `SYNLY_ANDROID_KEYSTORE_PASSWORD`, `SYNLY_ANDROID_KEY_ALIAS` 和 `SYNLY_ANDROID_KEY_PASSWORD`. 未设置时 tag 发布会失败, 分支/PR 和空 tag 手动触发仍构建 debug APK.

### 从便携版迁移到安装版

0.10.1 及更早的 Windows zip 与 Linux tar.gz 是解压即用的便携形态, 它们按 `-portable` 变体匹配更新资产, 而新版本只提供安装包, 所以旧实例不会自己跨过来, 需要手动迁移一次:

1. 退出正在运行的旧实例, Windows 从托盘退出, Linux 结束进程.
2. 安装新版本: Windows 运行 `synly-<version>-windows-<arch>-setup.exe`, Linux 解包 `synly-<version>-linux-<arch>-setup.tar.gz` 后执行 `./install.sh --silent`.
3. 从新的入口启动一次 (Windows 开始菜单, Linux `~/.local/bin/synly`), 确认设置与受信设备都还在, 再删除旧的解包目录.

迁移只更换程序文件: 数据目录不变, 安装与卸载都不会触碰它, 迁移后的版本可以继续自动更新. 安装布局见各平台小节.

### Windows

推荐使用 MSVC 工具链和 Windows 10/11 SDK. 音频依赖 Opus. 发布构建还需要动态 SDL2 和 Inno Setup 6.3 以上 (即 `ISCC.exe`, 放在 PATH 或默认安装位置, 也可以用 `SYNLY_ISCC` 指定).

```powershell
rustup default stable-x86_64-pc-windows-msvc
vcpkg install opus:x64-windows-static-md sdl2:x64-windows
$env:VCPKG_ROOT="C:\path\to\vcpkg"
just dist
```

Windows 的发布形态是 Inno Setup 安装包: `just dist` 产出 `synly-<version>-windows-<arch>-setup.exe`, 默认按当前用户安装到 `%LOCALAPPDATA%\Programs\Synly`, 全程不需要管理员权限, 卸载项, 开始菜单与桌面快捷方式都由安装器维护. 安装目录只放程序文件, 配置和日志仍在数据目录 (`%USERPROFILE%\.config\synly`), 升级与卸载都不触碰它.

Windows 主 GUI 使用 `asInvoker` manifest 以普通权限运行. 需要管理员输入能力时, GUI 优先请求本机 SYSTEM 输入服务 (`SynlyInputService`) 以 SYSTEM 身份拉起隐藏输入代理, 不弹 UAC. 服务未安装时, 首次授权会通过一次 UAC 自动安装并启动该服务 (延迟自动启动), 之后不再弹窗; 拒绝安装时回退到 `ShellExecuteW("runas")` 启动的 UAC 提权代理, 若主进程已持有提升令牌则直接继承当前令牌. 主进程与代理来自同一个构建产物, 避免 IPC 协议版本错配. 配置 `input.elevate_on_start = true` 后, 主实例会在恢复会话前完成上述提权, 失败时本次启动直接失败.

SYSTEM 输入代理在 `SendInput` 失败时会跟随当前输入桌面 (`OpenInputDesktop` + `SetThreadDesktop`, 参考 Sunshine 的设计), 因此 UAC 弹窗与锁屏期间可以继续注入鼠标键盘, 控制不中断. 安全桌面期间光标会钳制在主显示器并抑制边缘返回, 离开后重新锚定光标; `Ctrl+Alt+Del` 属于 Windows 安全注意序列, 无法通过 `SendInput` 注入. 服务管理命令为 `synly service install`, `synly service uninstall`, `synly service restart` 和 `synly service status`, GUI 设置页也提供卸载入口. 自动更新交给安装器落地, 覆盖程序文件前会把仍被占用的旧映像改名让位, 因此输入服务这类无法在升级期间停掉的进程不会挡住安装; 它仍映射着更新前的映像, 应用会在更新后的首次输入提权前用一次 UAC 重启该服务, 让它加载新版本, 这次 UAC 被取消时继续沿用当前服务, 输入能力不受影响. 非 SYSTEM 的 UAC 回退代理进入安全桌面时仍会暂停控制并触发紧急收回.

GUI 和提权子进程通过随机命名管道与随机 token 通信. 管道 DACL 只允许当前用户和 SYSTEM, 双方校验 IPC 版本, PID, session ID, 映像路径和安装目录. 服务控制管道只接受同目录 `synly.exe` 且位于当前控制台会话的请求, 拉起参数仅允许 UUID 管道名与 token. Windows release 不要求 Authenticode 签名, 因此请仅从可信来源获取程序, 并避免在其他用户可写目录中运行. 管道断开, 心跳超时或子进程退出时会立即释放输入状态.

### macOS

macOS 音频采集要求 macOS 14.0 或更高版本.

```shell
xcode-select --install
brew install pkg-config opus sdl2 sdl3
rustup default stable
cargo build --release
```

`just dist` 会启用 `sdl2-audio` 并把 SDL2 (Homebrew 上的 sdl2-compat 还需要 SDL3) 复制进应用包. 日常 `cargo run` 仍使用 AudioQueue.

### Linux

Debian 或 Ubuntu:

```shell
sudo apt update
sudo apt install -y build-essential pkg-config libopus-dev libsdl2-dev
rustup default stable
cargo build --release
```

Fedora:

```shell
sudo dnf install -y gcc gcc-c++ make pkgconf-pkg-config opus-devel SDL2-devel
rustup default stable
cargo build --release
```

Linux 发布包随附 SDL2, 可以播放对端音频, 系统采集和输入运行时目前仍不可用. 剪贴板同步不受影响, 包括剪贴板文件传输.

Linux 的发布形态是 `-setup.tar.gz` 安装包, 里面的 `install.sh` 把程序装到 `~/.local/opt/synly`, 并在 `~/.local/bin` 与 `~/.local/share/applications` 建立入口, 全程不需要 root:

```shell
tar -xzf synly-<version>-linux-<arch>-setup.tar.gz
./install.sh --silent
```

`./install.sh --uninstall` 卸载程序文件, 保留数据目录.

### Android

Android 端是剪贴板同步客户端, 支持通过局域网或系统已配对蓝牙设备主动连接桌面 host. 它复用 `crates/synly-core` 的协议与加密实现, 通过 uniffi 生成 Kotlin 绑定, UI 使用 Jetpack Compose. Android 10+ 限制后台应用读取剪贴板, 因此发送剪贴板必须由用户主动触发: 首页快速发送按钮或通知栏操作会通过透明的 `ClipboardReadActivity` 短暂抢占前台焦点完成读取, 读取后立即发送并关闭界面; 应用不会在剪贴板内容变化时自动读取和发送. 前台服务持有网络会话并负责重连.

Android 同步范围为文本, HTML, PNG 图片与受大小限制的文件, 不提供 RTF. 图片和接收文件通过 FileProvider 提供 content URI. Android 12 及以上每次读取剪贴板时系统可能显示提示, 这是平台行为.

构建 Android 核心库与绑定:

```shell
just android-core
```

构建 Android APK:

```shell
just android-build
```

默认会根据签名环境变量自动选择 debug 或 release, 也可以显式指定:

```shell
just android-build debug
just android-build release
```

如果存在 `secrets/synly-signing.env`, `just android-build` 会自动加载其中的签名配置并构建签名 release APK.

也可以使用 Android Studio 打开 `android/` 目录; 新 FFI 类型需要先重新生成绑定. 局域网首次配对时, 在桌面端确认 PIN 与指纹, 手机端输入同一 PIN 并核对指纹; 蓝牙首次连接通过应用身份授权对话框确认, 不输入第二组 PIN. 保存信任后使用长期 mTLS 重连.

## GUI 使用

直接运行 `synly` 启动 GUI.

```shell
synly
```

首次启动总是显示主窗口. 关闭窗口默认隐藏到托盘. 托盘菜单可以打开窗口, 连接或断开, 在剪贴板, 音频和输入的子菜单里直接选择关闭, 发送, 接收或双向, 检查更新, 以及退出应用. 左键单击托盘图标会显示并聚焦主窗口.

安全页可以设置仅在当前进程内有效的固定 PIN. 留空时 host 为每次未信任配对生成随机 PIN. 固定 PIN 不写入配置, 状态快照或日志.

设备页持续显示发现结果, 协议版本, 来源, 信任状态, 地址和广播能力. protocol version 不兼容的设备无法连接.

剪贴板, 音频和输入开关会立即发送 capability update. 开启新能力时, 本机等待对侧 ack 后再启动任务. 关闭能力时, 本地任务会立即停止. ack 超过 5 秒未返回时, 当前会话会受控重连.

设置页可以调整设备名, mDNS/LND, 剪贴板载荷限制, 缓存目录, 传输帧限制和后台行为. capability 变化会重新发布发现元数据. 设备名, 发现后端或传输限制变化使用受控重连, 剪贴板限制从下一项载荷开始生效.

## 命令行启动

`host` (别名 `listen`) 和 `join` (别名 `connect`) 子命令可以一行指定会话角色, 不需要修改配置中的角色字段:

```shell
synly host
synly join demo-device
synly connect 192.168.1.20:8080
```

未搭配 `--headless` 时, 子命令启动 GUI 并自动执行对应操作: host 开始监听, join 开始连接. `join` 的对端参数 `peer` 可以省略, 缺省时使用配置中的 `peer_query`. CLI 指定的角色和对端只对本次启动生效, 不会写入配置文件.

`--headless` 可以放在子命令之前或之后. 搭配 `--headless` 时进入静默模式, 不进行任何终端询问, 并只允许已建立长期 mTLS 信任的设备连接 (CLI 会自动把 `trusted_only` 视为 true). 请先在 GUI 中完成 PIN 配对并保存双方信任.

```shell
synly --headless host
synly --headless join demo-device
```

仅使用 `--headless` 而不带子命令时, 全部会话参数仍从 `config.toml` 读取. 配置缺少角色或可信策略时, 会在启动会话前直接失败.

## 配置文件

Synly 使用固定的四文件配置目录, 每个文件的顶层都有独立的 `version` 字段:

```text
~/.config/synly/
├── config.toml
├── gui-state.toml
├── identity.toml
└── trusted-devices.toml
```

- `config.toml` 保存用户设置和运行参数. 当前格式版本为 `5`. 输入方向, 屏幕边缘, 热键, 启动提权, 按键映射, 滚动反向, 原生滚动, 按住拦截开关, 应用事件过滤, 光标模式(`cursor_mode`, 三选一: `desktop`/`auto`/`game`)都位于 `[input]`. `[update]` 保存自动检查开关和跳过的版本. `[ui].hide_dock_when_hidden` 仅 macOS 生效.
- `gui-state.toml` 保存桌面 GUI 的首次运行标记和窗口尺寸. 当前格式版本为 `1`.
- `identity.toml` 保存 `device_id`, `private_key`, `public_key`. 当前格式版本为 `1`. 文件缺失时自动生成, 已存在但密钥无效时启动失败.
- `trusted-devices.toml` 使用 `[[devices]]` 保存可信设备和会话统计. 当前格式版本为 `1`.
- 未带版本号的已知旧文件按版本 `0` 迁移. 迁移由独立 migration 模块按版本顺序执行. 未知字段, 缺失必填字段和高于当前版本的文件都会导致启动失败, 不会被覆盖.

默认跨平台映射为 `Option <-> Win`, `Command <-> Alt`. 映射由发送端应用, 仅在 macOS 与 Windows 之间生效. 两张方向表均支持修改或清空; 多个来源键可以映射到同一个目标键, 同时按下时后按的来源键会被忽略, 直到最后一个来源键松开才释放目标键.

普通键使用 `a` 到 `z`, `0` 到 `9`, `f1` 到 `f12`, `enter`, `escape`, `backspace`, `tab`, `space`, `minus`, `equal`, `left_bracket`, `right_bracket`, `backslash`, `semicolon`, `apostrophe`, `comma`, `period`, `slash`, `caps_lock`, `insert`, `home`, `page_up`, `delete`, `end`, `page_down` 和方向键名称. 修饰键按平台使用 `left_ctrl`, `left_shift`, `left_option`, `left_command`, `left_alt`, `left_win` 及对应的 `right_` 名称. 实际可用键位仍受源端捕获和目标端注入能力限制.

`reverse_mouse_wheel` 和 `reverse_trackpad` 会同时反转水平与垂直滚动. macOS 和 Windows 都能区分普通滚轮与连续触控板滚动, 其中 Windows 通过事件附加信息识别触控板. 两个开关都可在 GUI 输入设置中修改, 修改后会自动重启输入任务.

`native_scroll_macos_to_windows` 和 `native_scroll_windows_to_macos` 是发送端生效的原生滚动开关, 只处理普通鼠标滚轮, 触控板始终按直通行为发送. macOS 机开启前者后, 普通滚轮按事件数折算为 Windows 档位; Windows 机开启后者后, 会把滚轮档位按固定 macOS 风格曲线换算成 macOS line 滚动. 关闭时保持原有直通行为. 两个开关都可在 GUI 输入设置中修改, 修改后会自动重启输入任务.

`filter_app_events` 默认开启, 仅控制端输入捕获会过滤非 HID 来源的合成按键和鼠标事件, 可用于规避 macOS IMK 在部分功能键后产生的幽灵按键; 该选项可在 GUI 输入设置中修改, 修改后会自动重启输入任务.

`input-screen-mock` 也可以模拟这个效果. 在 mock 界面勾选对应的原生滚动或反向滚动复选框后, 输入模拟会自动重启; mock 屏幕中的 48px 网格会根据滚轮输入平滑移动少量像素, 方便对比原生换算和方向设置前后的滚动差异. 平滑滚动复选框只影响 mock 的显示层, 不会改变真实滚动逻辑.

`elevate_on_start` 仅在 Windows 生效. 设置为 `true` 后, GUI 主实例和 Headless 都会在启动会话前请求 UAC 并启动管理员输入代理. macOS 和 Linux 会保存但忽略该字段.

接收端启用游戏光标模式后, 远端 `Motion` 不再换算成绝对坐标, 而是直接注入相对增量, 使锁定光标并读取相对移动的游戏(例如 MC 的 3D 光标, FPS 视角)能够跟随控制端鼠标. 设置中可选择桌面光标, 自动切换或游戏光标: 桌面光标固定绝对注入, 游戏光标固定相对注入, 自动切换按前台光标捕获状态动态选择, 捕获状态结束时切回桌面光标模式并继续保持远端控制. 全屏本身不算捕获状态, 自动切换只在系统光标被隐藏或范围被裁剪时生效, 游戏暂停菜单或设置界面(普通鼠标状态)不会触发. 该模式为单机或无反作弊游戏设计, 带 EAC/BattlEye/Vanguard 等反作弊的联机游戏可能忽略注入输入或存在封号风险. 固定游戏模式下边缘返回失效, 使用重置热键返回; 桌面模式下的边缘移动仍可正常返回操控端.

`elevate_on_start` 是严格配置 schema 的必填字段. 现有 `config.toml` 需要显式补充该字段, 本版本不执行自动迁移.

## 配置生效方式

| 配置 | 生效方式 |
|---|---|
| 通知, 日志级别, GUI 和启动行为 | 本地立即生效 |
| 剪贴板, 音频, 输入方向 | 当前会话内 capability 热协商 |
| 输入边缘和重置热键 | 推进 capability generation 并重建输入辅助通道 |
| 光标模式(桌面/自动/游戏) | 推进 capability generation 并重建输入辅助通道 |
| 剪贴板大小和缓存限制 | 下一项剪贴板载荷应用 |
| 角色, 对侧, 监听端口, 传输限制 | 重建监听器或会话 |
| capability 广播内容 | 保持当前会话并重新发布发现信息 |
| 设备名, 实例名, mDNS 或 LND 设置 | 重新启动发现服务并受控重连当前会话 |
| 撤销当前对侧信任 | 立即断开 |

## 验证

```shell
cargo test
cargo clippy --all-targets --all-features
```

协议热协商测试覆盖 generation 并发更新, stale epoch, ack 和 capability 开关状态. Windows 原生构建应运行 `cargo clippy --all-targets --all-features`, `cargo test` 和 `cargo build --bins`. 输入代理仍需要在普通应用, 管理员应用, 服务安装与卸载, UAC 拒绝, 代理崩溃, 签名发布包, UAC 弹窗与锁屏输入控制场景中进行真机验证.

## 音频代码来源

桌面音频包含 Sunshine 和 Moonlight 的移植与改写, 来源和随附许可全文见 [音频许可说明](licenses/audio/README.md). 当前移植范围, 有意差异和未完成验证见 [音频移植映射](docs/audio-port.md). 许可文本随附不等于已满足完整对应源码及全部依赖的分发要求.

## 协议兼容

当前协议版本为 `22`. 本版本不提供旧协议兼容层. 发现结果会携带协议版本, GUI 在连接前禁用不兼容设备.
