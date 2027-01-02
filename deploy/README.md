# iptv-rs Gate A 部署说明（28000 生产 / 28001 并行验证）

本目录给出两套 compose 样例：

- `deploy/compose.28001.yml`：28001 并行验证实例（`iptv-rs-m5`），不触碰 28000 生产。
- `deploy/compose.28000.yml`：28000 生产样例（`iptv-rs`），**只写文件、不自动上线**，必须 owner 批准后手工执行。

## Gate A 目录与挂载约定

| 目录（宿主机） | 容器路径 | 内容 | 挂载方式 |
|---|---|---|---|
| `output` / `jellyfin/iptv-api/output` | `/output` | `current.json`、`generations/<run_id>/`（不可变 generation）、顶层兼容镜像 `result.*`/`hls.*`/`data/*` | serve 读写（只读使用，实际由 update 写）；update 读写 |
| `runtime` / `runtime-prod` | `/runtime` | HLS 临时分片、序列状态 `state/`（`IPTV_RS_RUNTIME_DIR`） | serve 读写；**不存放密钥** |
| `secrets` / `secrets-prod` | `/run/secrets/iptv-rs` | `candidate-secrets.v1.json`（0600，原始上游 URL 与请求头） | **serve 只读 `:ro`**；update 读写 |

- 原始上游 URL / headers 只进入受限 secret store（`candidate-secrets.v1.json`，0600），不进入 generation、候选池、metadata、identity、日志或运维 API；顶层 legacy `result.txt`/`result.m3u` 作为 IPTV 产品输出由 update 从 generation 展开写入，旧二进制继续消费它们。
- serve 通过 `IPTV_RS_SECRET_STORE_PATH=/run/secrets/iptv-rs/candidate-secrets.v1.json` 只读解析 secret；`/m3u`、`/hls`、`/content` 等新服务路由读取 `output/current.json` 指向的 generation（并在内存中展开 secret 占位符），并在 generation 损坏时回退到上一个 committed generation。
- serve 进程内调度器在 compose 中用 `IPTV_RS_OPEN_UPDATE=false` 关闭：只读 secret 挂载下不让 serve 写 output/secrets；更新由独立的 `iptv-rs-update`（28000）/`iptv-rs-m5-update`（28001）one-shot 服务或宿主机 cron 触发。
- `deploy/compose.28000.yml` / `deploy/compose.28001.yml` 未使用 env 文件；镜像/目录/环境变量都直接写在 compose 中，如需覆盖请在部署机本地复制修改，不要把含密钥的文件提交进仓库。

## 1. 构建镜像

```bash
# 可选：备份 NAS 上旧的源码
ssh zhouchang@192.168.2.25 'rm -rf /vol2/1000/docker/iptv-rs-src.bak && mv /vol2/1000/docker/iptv-rs-src /vol2/1000/docker/iptv-rs-src.bak 2>/dev/null || true'
git archive HEAD | gzip | ssh zhouchang@192.168.2.25 \
  'mkdir -p /vol2/1000/docker/iptv-rs-src && tar -xzf - -C /vol2/1000/docker/iptv-rs-src'

# NAS 上（docker 需要 sudo）
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' \
  docker build -t iptv-rs:m8 /vol2/1000/docker/iptv-rs-src

# 28001 并行验证目录
sudo mkdir -p /vol2/1000/docker/iptv-rs/{output,runtime,secrets}
# 28000 生产目录（只在 owner 批准后创建/使用）
sudo mkdir -p /vol2/1000/docker/iptv-rs/{secrets-prod,runtime-prod}
```

`candidate-secrets.v1.json` 由 `update` 原子写入并设置为 0600（文件属主为容器内运行用户）。
建议部署前把 `secrets`/`secrets-prod` 目录权限设为仅运行用户可访问（`chmod 700`）。

## 2. 预跑一轮 update（写入 generation + secret store）

```bash
# 28001（compose one-shot，profile=update）
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml \
  run --rm iptv-rs-m5-update

# 或者等价 docker run：
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker run --rm \
  --name iptv-rs-m5-update \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28001 \
  -e IPTV_RS_RUNTIME_DIR=/run/secrets/iptv-rs \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  -v /vol2/1000/docker/iptv-rs/secrets:/run/secrets/iptv-rs \
  iptv-rs:m8 update --config-dir /config --output-dir /output --mode full
```

更新成功后会产生：

- `/output/current.json` + `/output/generations/<run_id>/`（`manifest.v1.json`、`result.txt`/`result.m3u` 占位符、`hls.txt`/`hls.m3u`、`data/candidate-pool.v1.json`、`data/candidate-metadata.json`）
- `/output/result.*`、`/output/hls.*` 等旧消费者兼容镜像（展开后的 IPTV 产品输出）
- `/output/data/catalog.reload`（运行中的 serve 下一次请求触发 reload）
- `/run/secrets/iptv-rs/candidate-secrets.v1.json`（0600）

`PUBLIC_URL` 决定 `result.m3u` / `hls.txt` / `hls.m3u` / `epg.xml` 中的对外地址；28001 用 `http://home.lan:28001`，28000 用 `http://home.lan:28000`。

## 3. 启动 serve

28001 并行验证：

```bash
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml up -d
```

28000 生产（**owner 批准后**；先停旧 `iptv-api` 但保留容器）：`sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28000.yml up -d`。也可以不启容器、只在宿主机直接跑 `iptv-rs serve`。

- 监听：`--listen 0.0.0.0:28001` 在 Gate A 下会显式绑定 `[::]:28001` 且 `IPV6_V6ONLY=0`（IPv4/IPv6 双栈）；健康检查仍用 `http://127.0.0.1:28001/stat`。
- 只读 secret：serve 挂载 `/run/secrets/iptv-rs:ro` + `IPTV_RS_SECRET_STORE_PATH`。
- 多实例并发更新/回滚由 `output/generations/.commit.lock` 串行化；不要在 update 进行中手工删 `generations/` 或 `current.json`。

## 4. 验证 28001 / 28000

```bash
base=http://home.lan:28001
# 常规端点
for p in /m3u /hls/m3u /txt /content /epg/epg.xml /epg/epg.gz /logo/CCTV-1.png /log/result /log/speed-test; do
  curl -sS -o /dev/null -w "$p %{http_code} %{content_type}\n" "$base$p"
done
# 分协议兼容路由（没有对应 ipv6 输出时按 generation 内容返回 404）
for p in /ipv4 /ipv4/m3u /ipv4/txt /hls/ipv4 /hls/ipv4/m3u /hls/ipv4/txt \
         /ipv6 /ipv6/m3u /ipv6/txt /hls/ipv6 /hls/ipv6/m3u /hls/ipv6/txt; do
  curl -sS -o /dev/null -w "$p %{http_code} %{content_type}\n" "$base$p"
done
# 运维 API 仅 loopback：在容器内查询
sudo docker exec iptv-rs-m5 wget -qO- http://127.0.0.1:28001/api/generation | head -c 500; echo
sudo docker exec iptv-rs-m5 wget -qO- http://127.0.0.1:28001/api/candidates | head -c 500; echo
sudo docker exec iptv-rs-m5 wget -qO- http://127.0.0.1:28001/api/runtime | jq '{encoder,profile,active_count,available_slots,catalog}'
```

Gate A 语义自检：

- `/hls/<canonical_channel_id>.m3u8`、`/hls/<legacy_candidate_id>.m3u8`、`/hls/<legacy_channel_key>.m3u8` 都能路由到同一频道；`/hls/m3u` 默认按 `legacy_hls_listing=true` 输出，冲突 legacy id 改用 canonical URL。
- `ambiguous_legacy_policy=first`（默认）：歧义 legacy URL 仍路由到首个映射，响应带 `X-Iptv-Ambiguous: true` / `X-Iptv-Canonical-Channel-Id`，`/api/runtime` 与 `/api/candidates` 标出 `ambiguous_legacy_ids`。
- `ambiguous_legacy_policy=reject`：歧义 legacy URL 返回 **410 Gone** + `{"error_code":"ambiguous_legacy_id", "canonical_paths":[...], "migration_hint": "..."}`，不会误播或返回无关 404。
- `/api/runtime`、`/api/candidates`、日志、错误响应不得出现原始 URL query/fragment/userinfo 或 headers 值；原始 URL 只存在于只读 secret store 与内存中的 producer/actor。

## 5. 定时 update / 回滚 / 修复镜像

```bash
# 定时 update（cron / systemd timer 示例，每 12 小时一次；避免与 serve 的只读 secret 冲突）
0 */12 * * * cd /vol2/1000/docker/iptv-rs-src && \
  docker compose -f deploy/compose.28000.yml run --rm iptv-rs-update >> /vol2/1000/docker/iptv-rs/update.log 2>&1

# 强制回滚到上一个 generation（重写顶层镜像 + 原子切 current + 写 catalog.reload）
docker compose -f deploy/compose.28000.yml run --rm iptv-rs-update \
  rollback --output-dir /output --run-id <run_id> --runtime-dir /run/secrets/iptv-rs

# 校验并从 committed generation 修复顶层 mirror
docker compose -f deploy/compose.28000.yml run --rm iptv-rs-update \
  repair-mirrors --output-dir /output --runtime-dir /run/secrets/iptv-rs
```

- 回滚是强制事务：校验目标 generation hash/schema → 从 secret store 展开顶层镜像 → 逐文件 rename → 写 `catalog.reload` → 原子切 `current.json` → post-commit 校验；任一步失败保留当前 committed generation。
- 回滚 generation pointer **不会**清空 `runtime/state` 的序列状态。禁止无序列持久化地降级到旧二进制，除非更换端口/URL 或确认客户端缓存过期。
- `repair-mirrors` 会按当前 committed generation 重新生成顶层镜像；旧二进制读取的顶层文件被破坏时使用。

## 6. 停止 28001 / 回滚 28000

```bash
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml down
# 28000 回滚（≤5 分钟）
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28000.yml down
sudo docker start iptv-api
curl -sS -o /dev/null -w '%{http_code}\n' http://home.lan:28000/m3u
```

`output`、`runtime`、`secrets` 保留不删，便于回滚与审计。

## 7. 仍未验证 / 边界

- 真实电视/App（品牌、型号、系统、App 版本）与 Safari 真机 H5 播放尚未验收；H5 验证页见 `tools/web-hls-verifier/README.md`，其 17 项 Node 测试通过但真实电视矩阵仍待 owner 提供设备。
- NAS 容器内的 IPv6 双栈实测（宿主 IPv6 路由/防火墙、`::ffff:` 映射地址）与 20 路混合负载资源门限尚未实测。
- QSV 硬解/硬编只在 Linux NAS 上验证；macOS 开发环境无 QSV。
- Gate B/C（完整只读 probe 调度、shadow `SourceQuality`、L1 暖备、自动软切）不在 Gate A 范围，默认关闭。
