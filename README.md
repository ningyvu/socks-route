# socks-route

给 3x-ui/Xray 的轻量 TCP SOCKS5 分流出站，Rust + Tokio。程序运行在中转机，后面接原有两台 SOCKS5 落地。

## Docker 快速使用

在 **Linux 中转机**上把下面的示例保存为 `config.toml`，换成两台 SOCKS5 落地的地址。支持域名和 IP，无认证就不填写 `username` 和 `password`。

```toml
listen = "127.0.0.1:10808"

[v6]
address = "ipv6-exit.example.net:1080"

[v4]
address = "ipv4-exit.example.net:1080"
# username = "replace-me"
# password = "replace-me"
```

用能读取该文件的普通用户启动容器。公开镜像无需登录，Docker 会按架构拉取 AMD64 或 ARM64 版本。

```bash
chmod 600 config.toml
docker run -d --init --name socks-route --restart unless-stopped --network host \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --user "$(id -u):$(id -g)" --ulimit nofile=16384:16384 \
  --mount "type=bind,source=$PWD/config.toml,target=/etc/socks-route/config.toml,readonly" \
  ghcr.io/ningyvu/socks-route:v0.4.3

docker logs socks-route
curl --proxy socks5h://127.0.0.1:10808 https://example.com/
```

在 3x-ui 新增 SOCKS 出站，地址填 `127.0.0.1:10808`，把要分流的 **TCP** 指向它。UDP 保留原路由。容器使用 host 网络，不需要映射端口。如 3x-ui 在普通 bridge 容器里，需让两者共享网络命名空间才能访问这个回环地址。改配置后执行 `docker restart socks-route`，不需要重建镜像。

## 使用二进制

从 GitHub Releases 下载对应架构的压缩包，或者按下面的 Docker 方式启动。发布流程构建 Linux x86-64 / ARM64、macOS Intel / Apple Silicon 和 Windows x64 / ARM64。Linux GNU 版发布目标使用 Ubuntu 22.04 构建。

```bash
cp config.example.toml config.toml
chmod 600 config.toml
# 编辑 config.toml 中的两个 address，再启动
./socks-route --config config.toml

# 单独测试，socks5h 确保 curl 把域名交给代理
curl -v --proxy socks5h://127.0.0.1:10808 https://example.com/
```

Windows 用 `.\socks-route.exe --config config.toml`。程序启动时读取一次配置，修改后重启。配置文件模式不会再用环境变量覆写文件设置。最小配置如下。

```toml
listen = "127.0.0.1:10808"

[v6]
address = "192.0.2.10:1080"

[v4]
address = "198.51.100.20:1080"
# username = "replace-me"
# password = "replace-me"
```

把两个示例 IP 换成实际落地的 SOCKS5 监听地址。可以填写 `exit.example.net:1080`、IPv4 或带方括号的 IPv6，如 `[2001:db8::10]:1080`。落地监听地址本身可以是 IPv4，即使该节点对外使用 IPv6。SOCKS5 本身不加密，沿用已有可信链路或隧道。不要将包含真实地址或账号密码的 `config.toml` 提交到仓库。

填写域名时，程序启动后由系统 DNS 解析**落地入口**，默认每 60 秒后台刷新，短时解析失败时保留上一组可用结果并重试。没有缓存地址的落地暂不可用。代理请求不会触发 DNS，目标网站域名仍由落地解析。

旧的命令行模式仍可用，例如 `./socks-route 192.0.2.10:1080 198.51.100.20:1080`。该模式通过 `V6_USER`、`V6_PASS` 和/或 `V4_USER`、`V4_PASS` 读取认证配置。

## 接到 3x-ui

1. 新建 SOCKS 出站 `socks-route`，地址 `127.0.0.1`，端口 `10808`，不填账号密码。
2. 新建路由规则，把你要分流的入站流量中 **TCP** 指向该出站，放在可能抢先匹配的宽泛规则之前。若需要保留直连、内网阻断等例外，把那些规则放在这条规则前面。**UDP 保留原路由**。
3. 让客户端把域名传给 Xray，并检查这条出站的实际目标仍然是域名。Xray 的路由策略 `AsIs` 不会为匹配而解析域名。它不能把客户端已经送来的 IP 变回域名，不需要为此改动其他依赖 IP 匹配的规则。
4. 如果 3x-ui 在 Docker 中，容器的 `127.0.0.1` 不等于宿主机的 `127.0.0.1`。可在同一网络命名空间运行，或在 Linux 上按既有部署方案配置 host 网络。程序故意只允许监听回环地址。

当前 Xray 配置片段（分别加入现有 `outbounds` 和 `routing.rules`，不要覆盖整份配置）。

```json
{
  "tag": "socks-route",
  "protocol": "socks",
  "settings": {
    "address": "127.0.0.1",
    "port": 10808
  }
}
```

```json
{
  "type": "field",
  "inboundTag": ["换成你的入站 tag"],
  "network": "tcp",
  "outboundTag": "socks-route"
}
```

参考 [Xray SOCKS 出站](https://xtls.github.io/config/outbounds/socks.html) 和 [Xray 路由](https://xtls.github.io/config/routing.html)。

## 实际如何选路

- **域名首次访问**先试 v6，原始域名原样传给落地。默认 250 ms 内没得到可用结果，就并行启动 v4，v6 仍可胜出。若 v6 先明确失败，则立即启动 v4。先就绪的路线胜出，另一条连接会关闭，客户端数据只发给胜出路线。中转机不查询目标的 A 或 AAAA 记录。
- **域名再次访问**按「域名 + 目标端口」读取上次返回目标数据的路线。比如 `example.com:443` 走 v4 成功，下一次直接走 v4。若缓存路线失败，会立即试另一条；若久未就绪，则按相同延迟启动备路。首路很快就绪时不会拨备路。默认 10 分钟后重新按 v6 优先尝试，命中不续期。缓存只存在内存中，容量固定为 16,384 项，哈希冲突会覆盖同槽旧项。
- **明确的 IP**按地址族走对应落地。程序不会用一个 IPv4 地址推测另一条 IPv6 地址，反之亦然。
- **“走了 v6 落地”不等于“目标连接是 IPv6”**。程序能选择落地，目标域名实际用 IPv4 还是 IPv6，由落地 SOCKS5 的解析和拨号策略决定。如果 v6 落地仍会用它自己的 IPv4 连目标，它报 CONNECT 成功后，中转不会换路。想强制两台落地分别用 IPv6 和 IPv4，需要在落地端配置。
- 只判断 SOCKS5 CONNECT 是否成功，不探测 TLS/HTTP、不按吞吐自动择优，已建立连接不迁移。只实现 TCP CONNECT，不实现 UDP ASSOCIATE 和 BIND。

## v6 已回成功，随后断开

从 v0.4.2 起，普通 SOCKS5 成功码本身不写入成功路线缓存。如果转发开始后 5 秒内，v6 落地在没有返回任何目标数据的情况下断开或报错，中转会为同一个「域名 + 目标端口」记一条短暂的失败记录，默认有效 30 秒，不超过 `route_ttl_secs`。

**已经发给 v6 的客户端数据不会重发。** 如果 v6 在任何客户端数据尚未写入、也没有返回目标数据时断开，中转可以在同一条客户端 SOCKS 连接里静默切 v4。已经写入数据时则只记录失败。客户端重新连接时，先给 v4 一次完整的拨号机会，不会在 250 ms 后再次让 v6 的提前成功抢占。收到 v4 的实际响应后，按正常路由 TTL 缓存。在这个缓存有效期内仍优先给 v4 完整机会，直到 v4 明确失败或超时，避免再次被 v6 的提前成功抢占。不同端口、显式 IP、手动指定的纯 v4 域名不受这条失败记录影响。若 v6 只是安静、既不关闭也不报错，不会被当成失败。无需开启 `connect_grace_ms` 就能从下一条连接生效，转发期间没有额外等待。

## Xray SOCKS 落地提前回成功

如果 SOCKS5 落地用的是 Xray，它可能先回 CONNECT 成功，再连接目标。目标连接失败后，下游 curl 可能只看到 TLS 握手断开。可以在**中转机**的现有 `[v6]` 小节增设：

```toml
[v6]
# 保留当前 address、username 和 password
connect_grace_ms = 1500
```

在收到上游 SOCKS 成功后，中转最多观察这段时间。观察期间 v4 可以按 `fallback_delay_ms` 并行建连并先胜出。不等于判定 v6 已失败，只是 v4 先就绪。若 v6 先收到实际数据，它立即就绪，不消耗该数据。若 v6 先关闭或重置，则淘汰这一路。若观察窗口结束时两路仍无其它候选胜出，安静的 v6 连接仍可使用，但不会把它记作已确认成功的新路线。这个窗口独立于 SOCKS 握手超时，默认 `0`（关闭），允许 `0–10000` 毫秒。

Xray 落地的 SOCKS 入站建议关闭嗅探，避免它等客户端的首个数据包才拨号。观察窗口不是连通性证明，断开晚于窗口或必须等应用数据才暴露的错误不会触发本次回退。为避免重复应用请求，程序不会重放任何客户端数据。窗口只影响建连，不能通过增大窗口提高转发吞吐。

已知某个域名只能走 v4，可以直接指定，首次连接也不用等。把下面一行放在 `config.toml` 顶层，也就是首个 `[v6]` 或 `[v4]` 之前。精确匹配，不含端口、不匹配子域名、不产生额外 DNS 查询。

```toml
force_v4_domains = ["api4.ipify.org"]
```

命令行模式的等效变量是 `V6_CONNECT_GRACE_MS`、`V4_CONNECT_GRACE_MS` 和 `FORCE_V4_DOMAINS`（逗号分隔）。

## 访问日志

在 `config.toml` 顶层（放在 `[v6]` 和 `[v4]` 前）加 `access_log = true` 并重启。命令行模式设 `ACCESS_LOG=true`。默认关闭。

```text
2026-12-04T07:00:00Z access target="api.ipify.org" port=443 route=v4 upstream=198.51.100.20:1080
```

时间为 UTC。每条客户端连接记录一行，包含目标域名或 IP、目标端口、最终使用的 v4/v6 路线和实际连接的落地 IP。竞速落选的路线不记录。日志是选路记录，不代表应用请求成功。不会记录 SOCKS 账号密码或数据内容。Docker 用 `docker logs -f socks-route` 查看。日志后台写入标准错误，队列写满时会报告跳过的条数，不阻塞代理连接。

## 参数

| TOML 键 | 环境变量（命令行模式） | 默认值 | 说明 |
|---|---|---:|---|
| `first_timeout_ms` | `FIRST_TIMEOUT_MS` | 800 | 域名首路的完整 SOCKS5 建连预算，含落地 TCP、认证、目标 CONNECT。范围 1–60000 |
| `fallback_delay_ms` | `FALLBACK_DELAY_MS` | 250 | 首选尚未就绪时，多久后并行启动备路，范围 0–60000。0 表示不并行，首选失败后再启动备路 |
| `final_timeout_ms` | `FINAL_TIMEOUT_MS` | 4000 | 域名第二路或 IP 字面量唯一路的预算，范围 1–60000 |
| `client_timeout_ms` | `CLIENT_TIMEOUT_MS` | 3000 | 本地握手预算，范围 1–60000，转发数据不受该超时限制 |
| `route_ttl_secs` | `ROUTE_TTL_SECS` | 600 | 记住成功路线多久，0 禁用，范围 0–86400 |
| `upstream_dns_refresh_secs` | `UPSTREAM_DNS_REFRESH_SECS` | 60 | 落地入口域名后台刷新间隔，范围 1–86400；失败时最多隔 5 秒重试，保留已有地址。不影响目标域名 |
| `max_connections` | `MAX_CONNECTIONS` | 4096 | 最大在途连接数，范围 1–65536。按进程 FD、内存预算调整 |
| `workers` | `WORKERS` | 2 | 异步工作线程数，范围 1–64 |

跨洲链路如果经常能连通但 800 ms 内没返回 SOCKS5 CONNECT，可以把首路预算提高到 `1200` 或按实际握手延迟调整。超时只影响当前连接尝试，命中且正常的线路不会额外等待。

## 从源码构建 Docker

复制并编辑 `config.example.toml` 为 `config.toml` 后，在仓库目录执行。

```bash
SOCKS_ROUTE_UID="$(id -u)" SOCKS_ROUTE_GID="$(id -g)" docker compose up -d --build
docker compose logs socks-route
```

## 编译与自测

```bash
cargo build --release --locked
python3 tests/check.py ./target/release/socks-route --config --dns --early-close --race --bench
```

原始压测版本使用 Rust 1.85.1 / Tokio 1.43.1。测试在本机启动两个模拟落地，不访问公网。覆盖原样传域名、IPv6 首路超时、IPv4 认证回退、命中和过期、端口隔离、IPv4/IPv6 字面量、失败码、TCP 半关闭和并发连接。吞吐对照是同一个本地模拟 SOCKS5、TCP 单流、每轮 128 MiB。一次发布版测试中，转发前后建连到首字节 p50 从 0.408 ms 到 0.489 ms，p95 从 0.618 ms 到 0.762 ms。单流吞吐中位数从 23.34 Gbit/s 到 15.48 Gbit/s。它只能说明本机增加一层转发的开销，不代表你 VPS 的实测性能。转发循环没有 DNS、选路、缓存访问或逐包日志。转发缓冲区为每个方向 32 KiB，建立后的 4096 个并发连接若都在转发，用户态转发缓冲区约 256 MiB，另有连接状态与内核缓冲开销。

## 开机自启（可选）

将程序装到 `/usr/local/bin/socks-route`，先把 `deploy/socks-route.service` 里的两个示例落地地址换掉，再安装到 `/etc/systemd/system/`。如果有账号密码，可在 `/etc/socks-route.env`（权限 `0600`）里配置，格式见样例。

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now socks-route
sudo systemctl status socks-route
```
