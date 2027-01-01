# 跨网同步剪贴板和文件

一台服务器使用一个 Bearer Token, 可以同时注册多台桌面主机. 客户端选择具体的主机加入, 只有连接到同一台主机的设备才会互相同步. 每台主机最多同时接入 8 个客户端. 设备都主动连接服务器, 不需要 LND, 固定家庭 IP 或路由器端口映射.

## 部署中转服务

1. 从 [GitHub Releases](https://github.com/azazo1/synly/releases) 下载匹配架构的 `synly-relay-<版本>-linux-<x86_64 或 aarch64>.tar.gz`, 按 `SHA256SUMS` 校验后解压. 也可以从仓库根目录执行 `cargo build --locked --release -p synly-relay`, 产物位于 `target/release/`. 两种方式都不需要桌面 GUI, 音频或输入依赖.
2. 在仓库外创建 `relay.toml`, 限制为运行服务的用户可读. 只需填写一个随机 Token, 可以用 `openssl rand -hex 32` 生成. 不要把真实 Token 提交到仓库.

```toml
bearer_token = "<替换为随机 Token>"
```

3. 在二进制所在目录执行 `./synly-relay --config /etc/synly/relay.toml`. 默认监听 `127.0.0.1:8787`, 只允许本机回环地址. 修改 Token 后重启服务.
4. 将域名解析到服务器, 给它配置有效的 HTTPS 证书. 在同一台机器上通过反向代理提供公网入口. 例如在 nginx 的 HTTPS `server` 块中加入:

```nginx
location /path1/path2/synly/ {
    proxy_pass http://127.0.0.1:8787/;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Authorization $http_authorization;
    proxy_buffering off;
    proxy_read_timeout 24h;
    proxy_send_timeout 24h;
}
```

保留 `proxy_pass` 末尾的 `/`, 让 nginx 把 `/path1/path2/synly/v1/hosts` 转发为 `/v1/hosts`. 如果使用独立域名且不需要前缀, 改用 `location /v1/` 和 `proxy_pass http://127.0.0.1:8787;`.

代理必须支持 HTTP/1.1 自定义 Upgrade 和长连接, 不能把 Authorization 记入日志. 只对外开放 HTTPS, 不把内部端口映射到公网. 客户端不跟随重定向. 本机联调时桌面端可使用 `http://127.0.0.1:8787`.

## 设置设备

1. 在桌面端和 Android 的 "设置" -> "跨网中转" 中启用中转, 填写相同的 HTTPS 地址和 Token. 地址可包含多级子路径, 不要追加 `/v1`. Token 不带 `Bearer ` 前缀, 不要复用 LND 的 Token.
2. 电脑在 "状态" 页点击 "中转监听" 即可注册. 同一台电脑一次只能选择本地监听或中转监听, 设置可以同时保留.
3. 在另一台电脑的 "设备" 页或 Android 首页选择主机. 直连和中转设备出现在同一列表, 同名设备可按 ID 区分. 中转失败时不会回退到直连.
4. 首次连接核对设备指纹和会话图, 完成 PIN 配对. 保存信任后可以通过长期 mTLS 重连. 中转只同步剪贴板和文件, 不转发键鼠控制与 UDP 音频.

Android 将中转凭据单独保存在应用私有设置中, 不随配置备份导出. 手动断开只清除上次连接目标. 使用手机流量时请留意文件大小.

也可以退出程序后在桌面端 `config.toml` 中配置:

```toml
[relay]
enabled = true
server_url = "https://example.com/path1/path2/synly"
bearer_token = "<替换为随机 Token>"
```

`enabled` 只启用中转功能和发现. GUI 会保存实际选择. 手动配置时, `[runtime]` 的 `connection = "host"` 搭配 `[relay]` 下的 `host_via_relay = true` 启用中转监听. `connection = "join"` 搭配 `[relay]` 下的 `selected_host = "<主机 UUID>"` 连接指定中转主机. 不指定时使用直连设置. 无人值守模式仍需事先配对.

## 认证边界与排查

`GET /v1/hosts` 返回可接入主机的名称, 设备 ID 和协议版本, 不占用连接. 主机通过 `/v1/host/<主机 UUID>` 注册, 客户端通过 `/v1/join/<主机 UUID>` 接入. 控制连接完成配对后, 双方通过 `/v1/<角色>/clipboard/<路由 ID>` 接通独立的剪贴板连接, 路由 ID 由已认证会话导出. 代理需要转发整个路径前缀.

所有请求都使用 `Authorization: Bearer <token>`. 持有 Token 的设备都能发现和注册主机, 发现结果不是信任凭据. 身份和剪贴板内容仍由 Synly 配对与双向 TLS 保护. 反向代理和中转服务可见 Token 和发现信息. 中转服务不落盘保存传输内容. Token 泄漏后更换服务器 Token 并重启, 必要时另行撤销设备信任.

| 状态 | 处理 |
| --- | --- |
| 401 | 核对 Token 和代理是否转发 Authorization. |
| 409 | 同一设备 ID 已注册, 检查是否重复启动或复制了设备身份. |
| 429 | 主机连接或服务器容量已满, 释放名额后重试. |
| 503 | 尚无等待中的 host, 检查 host 是否在线. 客户端会退避重试. |
| 400, 404 或返回普通网页 | 核对子路径前缀与代理的 Upgrade 设置, 预期为 101. |
