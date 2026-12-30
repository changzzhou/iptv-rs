# iptv-rs IPv6 源可用性调查与实测

- 调查时间：2026-12-30 08:00–08:30 CST
- 代码 worktree：`/Users/zhouchang/orca/workspaces/iptv-rs/iptv-rs-ipv6`
- 生产环境：NAS `192.168.2.25`，容器 `iptv-rs`（镜像 `iptv-rs:m5`），compose `/vol2/1000/docker/iptv-rs-src/deploy/compose.28000.yml`
- 原则：所有生产探测均为只读；没有改容器、compose、config、OpenWrt 或输出目录。端到端实验只写入 NAS `/tmp/iptv-investigation/`。

## 1. 结论

1. **NAS 宿主机和 Mac 都有可用的公网 IPv6 出网，不是 NAS 整个系统没有 IPv6。**
   - NAS `enp1s0d1` 有 `2409:8a50:a50:b490:8f42:.../64` 和 ULA `fd90:9256:7bb:0:39b7:.../64`，默认 IPv6 路由为 `via fe80::2e2:69ff:fe03:ba09`（OpenWrt 192.168.2.1）。
   - NAS `curl -6` 到 `ipv6.baidu.com`、`www.taobao.com` 均为 HTTP 200；到 `2400:3200::1` 完成 TCP 连接并返回 HTTP 404。
   - Mac 拿到同一全局前缀、同一 ULA、同一默认网关；`curl -6` 同样可以访问 Baidu/Taobao。
2. **生产 `iptv-rs` 容器确实没有任何 IPv6 出口，这是“容器内 IPv6 源全失败”的直接原因。**
   - `iptv-rs` 在 compose 自动创建的 `deploy_default` 网络里；该网络 `enable_ipv6=false`，只有一个 IPv4 子网 `172.21.0.0/16`。
   - 容器内 `/proc/net/if_inet6` 只有 `::1`，`ip -6 route` 为空；访问任意 IPv6 字面量立即得到 `Network unreachable`。
   - Docker daemon 本身已经开启 IPv6（`/etc/docker/daemon.json`：`"ipv6": true`、`"ip6tables": true`、`"fixed-cidr-v6": "fc00::/7"`）。已有 IPv6 网络（例如测试网络 `trim-v6`）上的临时容器能获得 IPv6 地址和默认路由并访问公网 IPv6。因此不需要改 OpenWrt，只需要让 iptv-rs 使用启用 IPv6 的 Docker 网络（或 host network）。
3. **代码没有提前过滤 IPv6 字面量，也没有硬编码只走 IPv4。**
   - `IpFamily::from_url` 通过 URL host 是否含 `:` 判断 IPv6；`ipv_type=all` 时 `Aggregator::add_candidate` 不会丢弃 IPv6 字面量。
   - `ipv6_support=True` 在现实现中只影响 `ipv_type_prefer=auto` 的排序（结果为 `[ipv6, ipv4]`），不会单独做网络探测或创建 IPv4-only client。
   - 测速使用默认 `reqwest::Client::builder().timeout(...).redirect(...).build()`，没有 `local_address`、IPv4-only resolver 或自定义 connector；`ffprobe` 也直接接收 URL。
   - 当前生产 `output/log/speed_test.jsonl` 里能直接看到 285 条 `ipv_type=ipv6` 的测速记录；代码确实把它们收集并测试了。
4. **但仅修 Docker 网络还不够：当前这批 IPv6 候选和 fanmingming 当前列表本身也没有多少可用源。**
   - 在 NAS 宿主机（有 IPv6）上用 `curl -6 -L` 重测生产日志中的同一批 285 条 IPv6 候选：**0 条成功**，232 条连接超时、53 条 HTTP 403。
   - fanmingming `tv/m3u/ipv6.m3u` 当前 82 条中，55 条 IPv6 字面量全部指向 `2409:8087:8:21::18:6610`，从 NAS 和 Mac 都是 302 后 HTTP 403；13 条 `livestream-bt.nmtv.cn` 也是 403；`Invalid/ipv6.m3u`、`Invalid/domainv6.m3u`、`Invalid/sdipv6.m3u` 抽样均为超时/403/AAAA 不可用。
   - 唯一验证到可用的 IPv6 路径来自 fanmingming 列表中 `0472.org` 的 CGTN 频道：绕过 OpenClash Fake-IP 后，`0472.org` 的 AAAA 指向 Cloudflare，主列表指向 CGTN CDN；其 IPv6 字面量 `http://[2409:8c50:a00:40d4:4c::5]/hls/yypdjlctzb_hd.m3u8` 加 `Host: english-livetx.cgtn.com` 可返回 1280x720 H.264/AAC 真流。但该地址在 4 次 host-network 小样本里只有 2 次成功，且 Rust 会把 `0472.org` 域名归类为 IPv4；不能把它当作稳定生产源。
5. **另有一个迁移遗留问题：生产 `/ipv6` 现在返回的是旧 Python 目录，不是 Rust 本轮结果。**
   - `output/ipv6/` 的 4 个文件时间戳是 2026-12-29 22:07，属于旧 Python 产出；Rust 在 2026-12-30 07:49 的更新没有覆盖或删除它。
   - 旧目录里的 88 条不是 88 条 IPv6：按 URL host 统计为 **53 条 IPv4 字面量 + 35 条域名，0 条 IPv6 字面量**。
   - HTTP 实测 `GET http://192.168.2.25:28000/ipv6` 仍返回 200，并返回这份旧的 20,325 字节 M3U；`/ipv6/txt` 返回 200、7,098 字节。
   - 本分支已修复 `write_outputs`：当某协议族本轮没有选中源时，删除该协议族旧的 `result.txt/result.m3u/hls.txt/hls.m3u`，避免继续被路由读取；该修复尚未部署到生产。

## 2. 按顺序排查证据

### 2.1 NAS 宿主机链路层

只读命令与关键输出：

```text
$ ip -6 addr show dev enp1s0d1
inet6 2409:8a50:a50:b490:8f42:6217:ccf:3a2f/64 scope global dynamic noprefixroute
inet6 fd90:9256:7bb:0:39b7:647c:12a8:b9e6/64 scope global noprefixroute
inet6 fd57:831d:2621:4999:f567:7266:d7ae:15b9/64 scope global deprecated dynamic noprefixroute
inet6 fe80::6204:db7b:b2da:16e4/64 scope link

$ ip -6 route show default
default via fe80::2e2:69ff:fe03:ba09 dev enp1s0d1 proto ra metric 100 pref medium

$ ip -6 route get 2400:3200::1
2400:3200::1 from :: via fe80::2e2:69ff:fe03:ba09 dev enp1s0d1 proto ra src 2409:8a50:a50:b490:8f42:6217:ccf:3a2f metric 100 pref medium
```

`/proc/sys/net/ipv6/conf/all/disable_ipv6 = 0`，`/proc/net/if_inet6` 包含 `enp1s0d1` 的全局 IPv6、ULA 和 link-local 地址。

外网探测（`curl -6 -L --connect-timeout 5 --max-time 10`）：

```text
URL=https://ipv6.baidu.com/      http=200 ip=2409:8c54:870:187:0:ff:b0d9:bb1c connect=0.032s
URL=https://www.taobao.com/     http=200 ip=2409:8c50:a00:2071:3::67 connect=0.008s
URL=https://[2400:3200::1]/     http=404 ip=2400:3200::1 connect=0.019s
```

`ping -6` 因 NAS 没有 `CAP_NET_RAW` 报 `Operation not permitted`，因此改用 TCP/curl 验证；curl 连接成功已经足够证明 IPv6 三层出网可用。

### 2.2 Mac 对照与 OpenWrt / RA / PD

Mac（`en1`）状态：

```text
inet6 2409:8a50:a50:b490:859:da4e:c06d:40f3/64 autoconf secured
inet6 2409:8a50:a50:b490:.../64 autoconf temporary
inet6 fd90:9256:7bb:0:c11:43de:1707:9081/64 autoconf secured
default fe80::2e2:69ff:fe03:ba09%en1
```

- Mac `curl -6` 到 `ipv6.baidu.com` 返回 200、到 `www.taobao.com` 返回 200。
- Mac `arp -an`：`192.168.2.1` 的 MAC 是 `0:e2:69:3:ba:9`；其 EUI-64 link-local 正是 `fe80::2e2:69ff:fe03:ba09`。
- Mac `traceroute6 2409:8087:8:21::18` 第一跳是 `2409:8a50:a50:b490:2e2:69ff:fe03:ba09`（OpenWrt），第二跳是上游 `2409:8050:1:1::1b`。
- 这证明 OpenWrt 正在向 LAN 发 RA，LAN 客户端获得全局前缀和 ULA，且 OpenWrt 对出站 IPv6 有转发/放行。**当前不需要修改 OpenWrt 的 RA/防火墙就能让 NAS/Mac 出 IPv6。**

限制：本次没有 OpenWrt SSH/LuCI 凭据（`root@192.168.2.1` 的 publickey/password 认证失败，LuCI 返回 403），所以未能直接读取 `/etc/config/network`、`/etc/config/firewall` 和 `odhcpd` 状态；上述判断来自 RA、路由表、邻居表、traceroute 以及双客户端实测。若后续要审计 OpenWrt 配置本身，需补充 OpenWrt 登录权限。

### 2.3 Docker 容器网络

生产容器：

```text
$ docker inspect iptv-rs --format '{{.HostConfig.NetworkMode}} ...'
deploy_default

$ docker network inspect deploy_default --format 'enable_ipv6={{.EnableIPv6}} ipam={{json .IPAM.Config}}'
enable_ipv6=false
ipam=[{"Subnet":"172.21.0.0/16","Gateway":"172.21.0.1"}]

$ docker exec iptv-rs cat /proc/net/if_inet6
00000000000000000000000000000001 01 80 10 80 lo

$ docker exec iptv-rs ip -6 route
（无输出）

$ docker exec iptv-rs wget -O /dev/null http://[2400:3200::1]/
wget: can't connect to remote host: Network unreachable
```

反向对照：容器内 `wget https://ipv6.baidu.com/` 会解析到 IPv4 `183.240.99.224` 并成功，因此“IPv4 可通”会掩盖 IPv6 不可达。

Docker daemon 与临时测试：

```text
/etc/docker/daemon.json:
  "ipv6": true
  "ip6tables": true
  "fixed-cidr-v6": "fc00::/7"

docker network ls:
  bridge           enable_ipv6=true   172.17.0.0/16 + fc00::/7
  deploy_default   enable_ipv6=false  172.21.0.0/16
  trim-v6          enable_ipv6=true   172.20.0.0/16 + 2001:db8:1::/64
```

- `docker run --rm --network host --entrypoint sh iptv-rs:m5`：共享宿主机的 `/proc/net/if_inet6` 和默认路由，能连接 `http://[2400:3200::1]/`，并访问 IPv6 Baidu。
- `docker run --rm --network trim-v6 --entrypoint sh iptv-rs:m5`：容器拿到 `2001:db8:1::3/64` 和默认路由，通过 Docker IPv6 NAT 访问 `2400:3200::1` 和 IPv6 Baidu。
- 结论：Docker daemon 的 IPv6 能力和 OpenWrt 转发都已具备；问题是 **compose 自动创建的 `deploy_default` 没有 `enable_ipv6`**。注意 `2001:db8:1::/64` 是文档保留前缀，只适合验证，不建议直接作为生产网络。

### 2.4 IPv6 候选与 iptv-rs 代码逻辑

生产配置相关值（`config.ini` + `user_config.ini` 合并后）：

```text
ipv6_support = True       # user_config.ini 覆盖 config.ini 的 False
ipv_type = all
ipv_type_prefer = auto    # 合并后 parse_ip_prefer = [Ipv6, Ipv4]
open_headers = True
user_agent = ''
```

代码路径：

- `src/update/config.rs:71-78`：`IpFamily::from_url()` 用 `reqwest::Url::parse` + `host_str().contains(':')` 判断 IPv6 字面量。
- `src/update/config.rs:786-804`：`ipv6_support` 仅在 `ipv_type_prefer=auto` 时决定是否把 `Ipv6` 放进偏好列表；没有网络探测，也不影响候选收集。
- `src/update/mod.rs:440-442`：只有 `ipv_type` 不允许该协议族时才拒绝候选；生产 `ipv_type=all`，所以 285 条 IPv6 字面量全部进入测速。
- `src/update/speed.rs:30-40`：`reqwest::Client::builder().timeout(...).redirect(...).build()`，使用默认 connector，没有 `local_address` 或 `Ipv4Only`。
- `src/update/speed.rs:536-590`：`ffprobe` 通过子进程直接接收 URL 和请求头；同样使用系统网络栈。
- `src/update/model.rs:252-356`：过滤/排序只在 `selected` 阶段处理；IPv6 候选在此前已经测速。

生产 `output/log/speed_test.jsonl` 统计（2026-12-30 07:49 的最新一轮）：

```text
总测速记录：2774
按 URL 协议：ipv4=1885, domain=604, ipv6=285
285 条 ipv6 的状态：timeout=231, unreachable=54, valid=0
```

此前 `docs/m5-validation.md` 记录的旧一轮结果为 `232 timeout + 53 unreachable`，状态计数略有差异（不同轮次/不同状态映射），但两轮都是 **285/285 失败**。

285 条 IPv6 候选的 host 分布：

```text
2409:8087:1a01:df::4077   215 条（容器内 214 timeout + 1 unreachable；宿主机重测 215/215 timeout；ottrrs.hl.chinamobile.com）
2409:8087:8:21::18          53 条（容器内 unreachable；fanmingming 同款 CMCC OTT）
其他 14 个 CMCC IPv6 地址   17 条
```

这解释了为什么任务背景里看到“232 timeout + 53 unreachable”（本次 07:49 新日志为 231/54，轮次不同但总失败数相同）：其中 53 条 `8:21::18` 在无 IPv6 路由的容器里会立即 `unreachable`；即使到宿主机上，它们也只是变成 302 后的 HTTP 403，而其余 232 条仍连接超时。

代码层面的两个语义限制（不是本次 0 结果的直接原因）：

- 域名即使有 AAAA，也被 `IpFamily::from_url` 归到 `ipv4`；Rust 的 `/ipv6/` 只代表“URL host 是 IPv6 字面量”，不代表“运行时走了 IPv6”。
- `ipv6_support` 当前只是排序偏好，不会做真实的 IPv6 连通性探测。若未来希望 `/ipv6/` 包含 AAAA 域名或自动判断网络是否可用，需要另做异步 DNS/remote-IP 分类和启动探测。

### 2.5 fanmingming/live IPv6 列表统计

当前 GitHub `main` 的真实路径：

- `tv/m3u/ipv6.m3u`
- `tv/m3u/Invalid/ipv6.m3u`
- `tv/m3u/Invalid/domainv6.m3u`
- `tv/m3u/Invalid/sdipv6.m3u`

需求里提到的 `tv/m3u/domainv6.m3u` 和 `tv/m3u/sdipv6.m3u` 当前在 GitHub 返回 404，它们实际位于 `Invalid/` 目录。

`raw.githubusercontent.com/.../tv/m3u/ipv6.m3u` 与 `https://live.fanmingming.cn/tv/m3u/ipv6.m3u` 字节一致：

```text
sha256 935849a6e2f083884a450510c6c000ee4535fc139f0fca168f51dcfcbfce44f8
```

统计（按一行一个 URL 计）：

| 文件 | 条数 | IPv6 字面量 | 域名 | IPv4 字面量 | 唯一 host | 备注 |
|---|---:|---:|---:|---:|---:|---|
| `tv/m3u/ipv6.m3u` | 82 | 55（1 个 host） | 27（3 个 host） | 0 | 4 | 55 条都是 `2409:8087:8:21::18:6610` |
| `Invalid/ipv6.m3u` | 166 | 158（35 个 host） | 8（1 个 host） | 0 | 36 | `ali-m-l.cztv.com` 8 条 |
| `Invalid/domainv6.m3u` | 100 | 0 | 100（1 个 host） | 0 | 1 | 全部是 `iptvrr.sh.chinamobile.com:6060` |
| `Invalid/sdipv6.m3u` | 166 | 139（4 个 host） | 27（3 个 host） | 0 | 7 | 含山东/CMCC 内网地址 |

`ipv6.m3u` 的 4 个 host 明细：

```text
2409:8087:8:21::18       55 条  (otttv.bj.chinamobile.com, port 6610)
livestream-bt.nmtv.cn    13 条
ali-m-l.cztv.com          8 条
0472.org                  6 条  (CGTN 系列)
```

因此 fanmingming 的“ipv6.m3u”不是纯 IPv6 列表：55 条是 CMCC 字面量，27 条是域名；域名中 `0472.org` 是 Cloudflare/CGTN CDN，而 `ali-m-l.cztv.com` 在当前 DNS 下甚至没有 AAAA。

### 2.6 实测结果

#### A. NAS 宿主机上批量测 fanmingming `ipv6.m3u` 全部 82 条

方法：`curl -6 -sS -L --connect-timeout 4 --max-time 10 -o /dev/null -w ...`（16 并发）。

```text
55 条 IPv6 字面量：curl exit=0, HTTP 403            （全部 55/55）
13 条 nmtv 域名：  curl exit=0, HTTP 403
8 条 cztv 域名：   curl exit=7, Couldn't connect
6 条 0472 域名：   curl exit=7, Couldn't connect
```

- 55 条 CMCC 字面量虽然能完成 TCP 连接（`2409:8087:8:21::18:6610`），但 302 后的 `Location` 立即返回 `HTTP/1.1 403 Forbidden`。换 User-Agent（空、curl、okhttp、IPTV、IPTV/2.0）结果不变；去掉末尾 `?` 返回 400，说明不是 UA 或简单 URL 格式问题，而是服务端按来源/签约/时效拒绝。
- 13 条 nmtv 能解析到真实 IPv6（如 `2409:8c50:a00:4088:5e::1e`）但没有成功流，仍为 403。
- `0472.org` 当前被 OpenClash Fake-IP 返回 `198.18.43.29`（IPv4 假地址），所以 `curl -6` 在系统解析下不能走 IPv6。用 Cloudflare DoH 查到真实 AAAA（`2606:4700:3031::6815:ff9`）并用 `--resolve` 强制 IPv6 后返回 HTTP 200 master playlist；该 master 指向 `english-livetx.cgtn.com`，后者在本网络解析到 `2409:8c50:a00:40d4:4c::5`（也有 AAAA）。

直接验证 CGTN CDN 的 IPv6 字面量：

```text
URL: http://[2409:8c50:a00:40d4:4c::5]/hls/yypdjlctzb_hd.m3u8
Header: Host: english-livetx.cgtn.com
结果: HTTP 200, HLS media playlist, 1280x720, H.264, 25fps, AAC
ffprobe: format=hls, video 1280x720/25fps, audio aac
```

#### B. Invalid 列表抽样

- `Invalid/ipv6.m3u`：每个唯一 host 抽 1 条，共 36 条（35 个 IPv6 host + `ali-m-l.cztv.com`）：
  - 35 个 IPv6 字面量全部 `curl -6` 4s 连接超时（`Failed to connect ... timeout`）；
  - `ali-m-l.cztv.com` 在系统 DNS 下没有可用 IPv6 AAAA，`curl -6` exit=7；
  - 可用 0 条。
- `Invalid/domainv6.m3u`：前 10 条全部是 `iptvrr.sh.chinamobile.com:6060`，DNS 能解析出 `2409:8087:1e04:21::102` / `2409:8087:1e68:21::21`，但 10/10 连接 4s 超时；可用 0 条。
- `Invalid/sdipv6.m3u`：抽样 15 条（覆盖 4 个 IPv6 host + 域名）：
  - `2409:8087:3c02:21:0:1:0:100a:6410` 9 条超时；
  - `2409:8087:74d9:21::6:80` 1 条超时；
  - `2409:8087:5e01:24::16:6610` 1 条超时；
  - `2409:8087:5e00:24::1e` 1 条先 302 到 `2409:8087:5e08:24::4:6410`，然后超时；
  - nmtv 1 条 403；cztv 和 0472 各 1 条因 DNS 无 AAAA/curl exit 7；
  - 可用 0 条。

结论：`Invalid/` 三个列表不是“Rust 分类错误导致的漏测”，而是当前网络下确实无法建立可用的 IPv6 连接。

#### C. 生产 285 条 IPv6 候选在 NAS 宿主机上重测

从 `/vol2/1000/docker/jellyfin/iptv-api/output/log/speed_test.jsonl` 取出 285 条 `ipv_type=ipv6` URL（仅写 `/tmp` 副本），在 NAS 宿主机用 `curl -6 -L --connect-timeout 4 --max-time 12` 重测：

```text
285 条总计：0 条成功
232 条：curl exit=28（连接超时）
 53 条：curl exit=0, HTTP 403
```

其中 53 条 `HTTP 403` 正是 `2409:8087:8:21::18:6610` 的 fanmingming 同款 CMCC OTT 地址；而 `2409:8087:1a01:df::4077` 的 215 条在宿主机上也全部超时。也就是说，**把 iptv-rs 容器恢复 IPv6 后，这 285 条当前候选仍不会产生任何有效 IPv6 源**；不能把 0 结果全部归因于 Docker 网络。

#### D. 容器内 vs host-network vs Mac

同一个 30 条测试集（fanmingming 字面量、生产 `1a01` 字面量、Invalid 字面量）在三种环境的结果：

| 环境 | 结果 |
|---|---|
| 生产 `iptv-rs` 容器（`deploy_default`） | 30/30 `Network unreachable` |
| 临时 `--network host` 容器 | fanmingming 55/13 域名的抽样全部 403；`1a01`/Invalid 超时；CGTN IPv6 字面量 200（成功轮次） |
| Mac（同 LAN，有 IPv6） | CMCC 字面量 403；`1a01`/Invalid 超时；CGTN IPv6 字面量 200 |

Mac 对照组的关键输出：

```text
http://[2409:8087:8:21::18]:...  http=403   ip=2409:8087:8:21::18
http://[2409:8087:1a01:df::4077]/...        curl: (28) timeout
http://[2409:8087:7000:20::4]:80/...        curl: (28) timeout
http://[2409:8c50:a00:40d4:4c::5]/...       http=200   ip=2409:8c50:a00:40d4:4c::5
```

这排除了“只有 NAS 网络有问题”的假设：同一套源在 Mac 上得到完全相同的成功/失败分布。

### 2.7 iptv-rs 小样本端到端更新

在 NAS `/tmp` 建临时配置和本地 HTTP 订阅（不挂载生产 config/output），使用同一 `iptv-rs:m5` 镜像跑 `update --mode full --concurrency 4`。测试订阅包含 3 条：

```text
CGTN英语:  http://[2409:8c50:a00:40d4:4c::5]/hls/yypdjlctzb_hd.m3u8
           #EXTVLCOPT:Host=english-livetx.cgtn.com
CCTV-1:    http://[2409:8087:8:21::18]:6610/otttv.../1.m3u8?
CGTN 0472: https://0472.org/hls/cgtnd.m3u8
```

结果：

- **`--network host`**：
  - `CGTN英语`（IPv6 字面量 + Host header）在 4 次运行中 2 次成功：`delay=6ms`、`speed=18.69–20.28 MiB/s`、`resolution=1280x720`、`h264/aac`、`ipv_type=ipv6`；成功运行生成了 `output/ipv6/result.m3u`、`ipv6/result.txt`、`ipv6/hls.m3u` 等文件。
  - `CCTV-1`（fanmingming CMCC 字面量）4/4 均为 `unreachable`（403）。
  - `CGTN 0472`（域名）4/4 有效，但 `ipv_type=ipv4`，因此只会进入 `ipv4/` 和顶层结果。
  - 说明：CGTN 这个 IPv6 字面量是本次从 0472 的 master playlist 推导出的测试源，不是 fanmingming `ipv6.m3u` 原本的 URL，且源本身有间歇性；不能作为长期稳定源的证据。
- **`--network deploy_default`**：
  - 同样的更新只选出 1 条（`CGTN 0472` 域名走 IPv4），两个 IPv6 字面量均 `unreachable`；
  - `/tmp` 临时输出中没有 `ipv6/` 文件。
- `check-config --probe --json`（host network）：
  - CGTN IPv6 字面量 + Host header：`status=200`, `playlist_kind=media`, `segments=3`；
  - fanmingming CMCC 字面量：`status=403`, `error=HTTP 403 Forbidden`；
  - `0472.org`：`status=200`, `playlist_kind=master`, `segments=1`。

## 3. 生产 `/ipv6` 旧产物问题（已在本分支加修复）

旧 Python 产出仍在：

```text
output/ipv6/result.txt  2026-12-29 22:07:31  7098 B
output/ipv6/result.m3u  2026-12-29 22:07:31 19071 B
output/ipv6/hls.txt     2026-12-29 22:07:31  6011 B
output/ipv6/hls.m3u     2026-12-29 22:07:31 17984 B
output/result.txt       2026-12-30 07:49:26 18244 B   <- Rust 本轮
```

对旧 `output/ipv6/result.txt` 的 URL host 解析：

```text
总计 88 条
IPv4 字面量：53 条
域名：35 条
IPv6 字面量：0 条
```

例如旧文件中的 `CCTV-1` 是 `http://122.136.195.178:8085/...`，`CCTV-3` 是 `shangyan-livod-cdn.cmsrict.com/...`，都不是 IPv6。旧 Python 的“ipv6 列表”实际是按来源/域名规则分类，并未保证地址是 IPv6。

`iptv-rs` 当前的 `write_outputs` 在某个 family 没有选中源时会 `continue`，不删除旧目录；因此生产 `/ipv6` 仍返回 200 和旧文件。已在 worktree 修复：

- 在 `src/update/output.rs` 增加 `clear_stale_family_files`：当本轮某协议族没有选中候选时，删除该族旧的 `result.txt`、`result.m3u`、`hls.txt`、`hls.m3u`，并尽量移除空目录；
- 增加单元测试 `write_outputs_removes_stale_empty_family_files`；
- 验证：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test` 全部通过（95 个测试）。

**该修复尚未部署到生产**；部署并执行一次更新后，生产 `/ipv6` 应从“200 返回旧 88 条”变为满足路由契约的 404（无 6 结果时），或返回新生成的真正 IPv6 字面量结果。

## 4. 修复建议（按优先级）

### P0：让 `iptv-rs` 容器拥有 IPv6 网络

推荐方案 A（保留 bridge 隔离，最小生产语义变化）：

1. 为 compose 项目创建独立网络，开启 IPv6，使用私有 ULA 前缀，例如：

   ```yaml
   services:
     iptv-rs:
       networks: [iptv-v6]

   networks:
     iptv-v6:
       enable_ipv6: true
       ipam:
         config:
           - subnet: 172.30.0.0/24
           - subnet: fd00:1:2:3::/64
   ```

   实际 ULA 前缀应避开本 LAN 已用的 `fd90:9256:7bb::/48` 和 Docker 现有 `fc00::/7`、`fd7a:115c:a1e0::/64`。
2. 编辑 compose 后需要重建网络（现有 `deploy_default` 不能原地变成 IPv6）；不要直接把 `2001:db8:1::/64` 当作生产网段。
3. 本机 daemon 已满足 `ipv6=true`、`ip6tables=true`，无需改 `/etc/docker/daemon.json`。
4. 不建议直接复用现有 `trim-v6`（试验用文档前缀），但已验证该类型的 IPv6 bridge 能出公网。

方案 B（最快验证，接受 host network 代价）：

- 把服务改成 `network_mode: host`，去掉 `ports: 28000:28001`，把 `--listen` 改为 `0.0.0.0:28000`（healthcheck 同步改 28000）。
- 临时 `docker run --rm --network host` 已验证能直接使用宿主机 IPv6；代价是失去 bridge 隔离、端口映射和端口级网络命名空间。

### P0：清理生产旧 `ipv6/` 产物

- 部署包含本分支 `clear_stale_family_files` 的镜像并触发一次成功更新；或由运维人员仅删除/备份旧 `/vol2/1000/docker/jellyfin/iptv-api/output/ipv6/` 后重启/更新。
- 在清理前，`GET /ipv6` 的 200 响应不可信：它是旧 Python 的 IPv4/域名混合结果，0 条 IPv6 字面量。

### P1：替换不可用的 IPv6 源，而不是继续扩大重试

建议将以下源从 IPv6 候选池剔除或移入 blacklist/未验证列表：

- `2409:8087:1a01:df::4077` 的 215 条 `ottrrs.hl.chinamobile.com`（宿主机 4s 内超时）；
- fanmingming `2409:8087:8:21::18:6610` 的 55 条 CMCC OTT（宿主机/Mac 均 302→403）；
- `Invalid/` 三个列表中的 `2409:8087::/32` 地址、`iptvrr.sh.chinamobile.com:6060` 和 nmtv/cztv/0472 的失效组合；
- 特别是不要把“域名有 AAAA”直接当成可用 IPv6 源；必须实测 TCP/TLS 和 HLS 分片。

可以保留的验证线索：

- `0472.org` → `english-livetx.cgtn.com/hls/yypdjlctzb_hd.m3u8` 这条路径能通过真实 IPv6 返回 1280x720 H.264/AAC；如果要使用它，建议直接写 CGTN 的域名 URL（由 DNS 解析），或在确认 IPv6 DNS 不被 Fake-IP 干扰时转成 IPv6 字面量 + `Host` header。该源目前有间歇性，不应作为唯一 IPv6 源。
- 继续寻找**非 CMCC 内网、非 403、可稳定返回 HLS 分片**的公网 IPv6 源后再扩大 `output_urls_limit`。

### P1：按需要调整 DNS/Fake-IP 与代码分类

- 当前 OpenClash Fake-IP 对 `0472.org` 返回 `198.18.43.29`，使 `curl -6`/DNS 端看不到真实 AAAA；若希望这类源稳定走 IPv6：
  - 在 OpenClash Fake-IP Filter 中排除 `0472.org` 及相关 CGTN 域名，或为 IPv6 测试提供真实的 AAAA 解析；
  - iptv-rs 增加按解析地址（DNS/remote IP）而不是只看 URL 字面量的协议族分类，并把实际连接使用的地址写入日志/结果元数据。
- 当前 `ipv6_support` 只是排序开关；如果要实现旧 Python 配置注释里的“检测当前网络是否支持 IPv6”，应在启动/更新前探测实际 IPv6 出口并把结果用于候选筛选，而不是仅改 `ipv_type_prefer`。

### P2：OpenWrt

- 对 LAN 出站 IPv6 已无需改动：RA、全局前缀、默认路由、OpenWrt 转发和 NAT/上游路由在 NAS/Mac 上都已验证正常。
- 后续如要审计 OpenWrt 本身的 `network`/`firewall`/`odhcpd` 配置，再补 OpenWrt SSH/LuCI 权限；本次未修改任何 OpenWrt 配置。

## 5. 复现命令索引

- 宿主机链路与 DNS：

  ```bash
  ssh zhouchang@192.168.2.25 'ip -6 addr; ip -6 route; ip -6 route get 2400:3200::1'
  ssh zhouchang@192.168.2.25 'curl -6 -sS -L --connect-timeout 5 -o /dev/null -w "%{http_code} %{remote_ip}\n" https://ipv6.baidu.com/'
  ```

- 容器网络：

  ```bash
  ssh zhouchang@192.168.2.25 'sudo docker inspect iptv-rs --format "{{.HostConfig.NetworkMode}}"'
  ssh zhouchang@192.168.2.25 'sudo docker exec iptv-rs cat /proc/net/if_inet6'
  ssh zhouchang@192.168.2.25 'sudo docker exec iptv-rs wget -O /dev/null http://[2400:3200::1]/'
  ```

- host-network 对照：

  ```bash
  sudo docker run --rm --network host --entrypoint sh iptv-rs:m5 -c \
    'wget -O /dev/null https://ipv6.baidu.com/; echo $?'
  ```

- 生产候选重测：使用 `/tmp` 中从 `speed_test.jsonl` 导出的 URL 列表，`curl -6 -sS -L --connect-timeout 4 --max-time 12 -o /dev/null -w '%{http_code} %{remote_ip} %{errormsg}\n'`，16 并发。

> 本次没有修改任何生产容器、compose、config、output 或 OpenWrt 配置；只修改了 worktree 中的 `src/update/output.rs`、新增测试和本调查文档。
