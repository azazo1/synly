# 跨网同步剪贴板和文件

每组使用一台在线的桌面 host 和最多 8 个 join. 例如家里的电脑做 host, 办公电脑和使用手机流量的 Android 设备做 join. 两台 join 之间的数据也经 host 转发, 因此 host 必须在线. 这不是离线存储服务. 不需要 LND, 固定家庭 IP 或路由器端口映射.

## 部署中转服务

1. 在服务器上从仓库根目录执行 `cargo build --release -p synly-relay`. 这个目标不需要桌面 GUI, 音频或输入依赖.
2. 在仓库外创建 `relay.toml`, 限制为运行服务的用户可读. 每个组使用一个独立的随机 Bearer Token, 可以用 `openssl rand -hex 32` 生成. 下方占位符必须替换, 不要把真实 Token 提交到仓库.

```toml
version = 1

[groups]
home = "<home-token>"
office = "<office-token>"
```

3. 启动服务, 例如 `./target/release/synly-relay --config /etc/synly/relay.toml`. 默认监听 `127.0.0.1:8787`, 只允许本机回环地址. 修改组或 Token 后重启服务.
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

保留 `proxy_pass` 末尾的 `/`, 让 nginx 把 `/path1/path2/synly/v1/home/host` 转发为 `/v1/home/host`. 如果使用独立域名且不需要前缀, 改用 `location /v1/` 和 `proxy_pass http://127.0.0.1:8787;`.

代理必须支持 HTTP/1.1 自定义 Upgrade 和长连接, 不能把 Authorization 记入日志. 只对外开放 HTTPS, 不把内部端口映射到公网. 客户端不跟随重定向. 本机联调时桌面端可使用 `http://127.0.0.1:8787`.

## 设置设备

关闭桌面程序, 在每台桌面设备原有的 `config.toml` 中添加相同的表, 不改原有版本号:

```toml
[relay]
server_url = "https://example.com/path1/path2/synly"
group = "home"
bearer_token = "<home-token>"
```

`server_url` 可填根地址或多级子路径, 末尾的 `/` 可省略. 客户端会在此前缀后追加 `/v1/<组名>/host` 或 `/v1/<组名>/join`, 不要手动加 `/v1`. 组名区分大小写, 支持 1-64 位英文字母, 数字, `-` 和 `_`. Token 只填值, 不带 `Bearer ` 前缀. 建议使用 64 位随机十六进制值. 不要将 LND 的 Token 复用于中转.

- 桌面 host: 在已有 `[runtime]` 中设 `connection = "host"` 和 `clipboard_mode = "both"`. 启动同步. 有 `[relay]` 时 host 仅接受中转连接, 不监听局域网端口, 不把同组内容广播到其他网络的直连会话. 要恢复直连 host, 删除该表并重启.
- 桌面 join: 设置 `connection = "join"`, `peer_query = "relay:"`, `clipboard_mode = "both"`. 也可在 GUI 的目标栏填写 `relay:`. 指定普通设备名或地址时仍使用直连, 中转失败不会自动改为局域网连接.
- Android: 在首页展开 "通过中转跨网连接", 填写相同的 HTTPS 地址, 组名和 Token, 点击 "连接中转组". 连接目标保存在应用私有设置中用于重连, 不随设置备份导出. 使用流量时请留意文件大小. 手动断开会清除上次连接目标.
- 首次连接请逐台核对设备指纹和会话图, 完成 PIN 配对. 双方保存信任后可以通过长期 mTLS 重连. 无人值守模式仍需事先配对. 中转只开放剪贴板和文件, 不转发键鼠控制与 UDP 音频. 现有剪贴板方向及文件大小限制仍然生效.

## 认证边界与排查

中转服务接收 `GET /v1/<组名>/host` 或 `GET /v1/<组名>/join`, 请求头使用 `Authorization: Bearer <token>`. HTTPS 保护请求, 反向代理和中转服务可见组名和 Token. Token 只控制能否接入该组, 任何持有者均可尝试注册 host. 设备身份和剪贴板内容继续受 Synly 自己的配对与 mTLS 保护. 中转服务不落盘保存传输内容, 但可观察连接时间, 流量大小和首次配对的公开握手信息. Token 泄漏后更换该组 Token 并重启服务, 必要时另行撤销设备信任.

| 状态 | 处理 |
| --- | --- |
| 401 | 核对组名, Token 和代理是否转发 Authorization. |
| 409 | 已有 host 在等待连接, 请保留一台 host. |
| 429 | 该组的 8 条连接已占满, 断开一台后重试. |
| 503 | 尚无等待中的 host, 检查 host 是否在线. 客户端会退避重试. |
| 400, 404 或返回普通网页 | 核对子路径前缀与代理的 Upgrade 设置, 预期为 101. |
