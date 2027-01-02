# iptv-rs Gate A 部署说明（28000 生产 / 28001 并行验证）

本目录给出两套 compose 样例：

- `deploy/compose.28001.yml`：Gate A 并行验证实例（service `iptv-rs-m5` / `iptv-rs-m5-update`），镜像使用独立 tag **`iptv-rs:gate-a`**；两个 service 都接入外部网络 **`iptv-v6`**（顶层 `networks.iptv-v6.external: true`），不会落到 `enableIPv6=false` 的默认 `deploy_default` 网络，也不触碰 28000 生产。
- `deploy/compose.28000.yml`：28000 生产样例（`iptv-rs`），镜像仍是现有 **`iptv-rs:m8`**，**本轮不做任何生产切换、不重建/不覆盖 `iptv-rs:m8`**；只写文件、不自动上线，必须 owner 批准后手工执行。

> 注意：不要用验证构建覆盖 `iptv-rs:m8`。验证镜像统一构建为 `iptv-rs:gate-a`；28000 生产暂不动。

## Gate A 目录与挂载约定

| 环境 | 宿主机目录 | 容器路径 | 内容 | 挂载方式 |
|---|---|---|---|---|
| 28001 验证 | `/vol2/1000/docker/iptv-rs/output` | `/output` | `current.json`、`generations/<run_id>/`（不可变 generation）、顶层兼容镜像 `result.*`/`hls.*`/`data/*` | serve 读写（实际由 update 写）；update 读写 |
| 28001 验证 | `/vol2/1000/docker/iptv-rs/runtime` | `/runtime` | HLS 临时分片、序列状态 `state/`（`IPTV_RS_RUNTIME_DIR`） | serve 读写；**不存放密钥** |
| 28001 验证 | `/vol2/1000/docker/iptv-rs/secrets` | `/run/secrets/iptv-rs` | `candidate-secrets.v1.json`（0600，原始上游 URL 与请求头） | **serve 只读 `:ro`**；update 可写 |
| 28000 生产（暂不动） | `/vol2/1000/docker/jellyfin/iptv-api/output`、`/vol2/1000/docker/iptv-rs/{runtime-prod,secrets-prod}` | `/output`、`/runtime`、`/run/secrets/iptv-rs` | 同上 | 同左；仅 owner 批准后使用 |

28001 的 `output`/`runtime`/`secrets` 三个目录已与 `deploy/compose.28001.yml` 的挂载路径一一对应（`secrets` 只挂给 serve `:ro`，update one-shot 以可写方式挂同一目录）。

- 原始上游 URL / headers 只进入受限 secret store（`candidate-secrets.v1.json`，0600），不进入 generation、候选池、metadata、identity、日志或运维 API；顶层 legacy `result.txt`/`result.m3u` 作为 IPTV 产品输出由 update 从 generation 展开写入，旧二进制继续消费它们。
- serve 通过 `IPTV_RS_SECRET_STORE_PATH=/run/secrets/iptv-rs/candidate-secrets.v1.json` 只读解析 secret；`/m3u`、`/hls`、`/content` 等新服务路由读取 `output/current.json` 指向的 generation（并在内存中展开 secret 占位符），并在 generation 损坏时回退到上一个 committed generation。
- serve 进程内调度器在 compose 中用 `IPTV_RS_OPEN_UPDATE=false` 关闭：只读 secret 挂载下不让 serve 写 output/secrets；更新由独立的 `iptv-rs-update`（28000）/`iptv-rs-m5-update`（28001）one-shot 服务或宿主机 cron 触发。
- `deploy/compose.28000.yml` / `deploy/compose.28001.yml` 未使用 env 文件；镜像/目录/环境变量都直接写在 compose 中，如需覆盖请在部署机本地复制修改，不要把含密钥的文件提交进仓库。

## 1. 构建验证镜像（不覆盖生产 tag）

```bash
# 可选：备份 NAS 上旧的源码
ssh zhouchang@192.168.2.25 'rm -rf /vol2/1000/docker/iptv-rs-src.bak && mv /vol2/1000/docker/iptv-rs-src /vol2/1000/docker/iptv-rs-src.bak 2>/dev/null || true'
git archive HEAD | gzip | ssh zhouchang@192.168.2.25 \
  'mkdir -p /vol2/1000/docker/iptv-rs-src && tar -xzf - -C /vol2/1000/docker/iptv-rs-src'

# NAS 上（docker 需要 sudo）：28001 验证镜像用独立 tag iptv-rs:gate-a；
# 不要重建或覆盖生产中 28000 正在使用的 iptv-rs:m8。
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' \
  docker build -t iptv-rs:gate-a /vol2/1000/docker/iptv-rs-src

# 28001 并行验证目录（与 compose.28001.yml 的 output/runtime/secrets 挂载一致）
sudo mkdir -p /vol2/1000/docker/iptv-rs/{output,runtime,secrets}
# 28000 生产目录（只在 owner 批准 Gate A 上生产后创建/使用；当前勿动）
sudo mkdir -p /vol2/1000/docker/iptv-rs/{secrets-prod,runtime-prod}
```

- 28000 生产暂不动：`deploy/compose.28000.yml` 仍使用 `iptv-rs:m8`，不要在本轮覆盖该 tag。
- `iptv-v6` 是外部网络，需已存在（28000 生产 compose 也使用它）；部署前确认：`sudo docker network inspect iptv-v6 >/dev/null`。不存在时由运维按 NAS 现有 IPv6 网络配置创建后再启动 28001。
- `candidate-secrets.v1.json` 由 `update` 原子写入并设置为 0600（文件属主为容器内运行用户）。
- 建议部署前把 `secrets`（以及生产启用后的 `secrets-prod`）目录权限设为仅运行用户可访问（`chmod 700`）。

## 2. 预跑一轮 update（写入 generation + secret store）

```bash
# 28001（compose one-shot，profile=update；使用 iptv-rs:gate-a 并接入 iptv-v6）
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml \
  run --rm iptv-rs-m5-update

# 或者等价 docker run（同样只写 /vol2/1000/docker/iptv-rs/{output,secrets}）：
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker run --rm \
  --name iptv-rs-m5-update \
  --network iptv-v6 \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28001 \
  -e IPTV_RS_RUNTIME_DIR=/run/secrets/iptv-rs \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  -v /vol2/1000/docker/iptv-rs/secrets:/run/secrets/iptv-rs \
  iptv-rs:gate-a update --config-dir /config --output-dir /output --mode full
```

更新成功后会产生：

- `/output/current.json` + `/output/generations/<run_id>/`（`manifest.v1.json`、`result.txt`/`result.m3u` 占位符、`hls.txt`/`hls.m3u`、`data/candidate-pool.v1.json`、`data/candidate-metadata.json`）
- `/output/result.*`、`/output/hls.*` 等旧消费者兼容镜像（展开后的 IPTV 产品输出）
- `/output/data/catalog.reload`（运行中的 serve 下一次请求触发 reload）
- `/run/secrets/iptv-rs/candidate-secrets.v1.json`（0600）

`PUBLIC_URL` 决定 `result.m3u` / `hls.txt` / `hls.m3u` / `epg.xml` 中的对外地址；28001 用 `http://home.lan:28001`，28000 用 `http://home.lan:28000`。

## 3. 启动 serve

28001 并行验证（service 使用 `iptv-rs:gate-a`，并已接入外部 `iptv-v6`）：

```bash
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml up -d
# 确认两个 service 都在 iptv-v6，而不是默认 deploy_default：
sudo docker inspect -f '{{.Name}} {{range $k,$v := .NetworkSettings.Networks}}{{$k}} {{end}}' iptv-rs-m5
sudo docker inspect -f '{{.Name}} {{range $k,$v := .NetworkSettings.Networks}}{{$k}} {{end}}' iptv-rs-m5-update 2>/dev/null || true
```

28000 生产**本轮暂不动**（仍用 `iptv-rs:m8`）；仅在 owner 批准 Gate A 上生产后，先停旧 `iptv-api`（保留容器）再执行 `sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28000.yml up -d`。

- 监听：`--listen 0.0.0.0:28001` 在 Gate A 下会显式绑定 `[::]:28001` 且 `IPV6_V6ONLY=0`（IPv4/IPv6 双栈）；健康检查仍用 `http://127.0.0.1:28001/stat`。容器能拿到的 IPv6 地址由 `iptv-v6` 网络提供。
- 只读 secret：serve 挂载 `/run/secrets/iptv-rs:ro` + `IPTV_RS_SECRET_STORE_PATH=/run/secrets/iptv-rs/candidate-secrets.v1.json`；update 挂载同一目录可写。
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
# 28001 验证环境：定时/手工 update（gate-a 镜像，可写 secrets，写 output/generations）
0 */12 * * * cd /vol2/1000/docker/iptv-rs-src && \
  docker compose -f deploy/compose.28001.yml run --rm iptv-rs-m5-update >> /vol2/1000/docker/iptv-rs/update.log 2>&1

# 28001 验证环境：强制回滚 / 修复顶层 mirror
docker compose -f deploy/compose.28001.yml run --rm iptv-rs-m5-update \
  rollback --output-dir /output --run-id <run_id> --runtime-dir /run/secrets/iptv-rs
docker compose -f deploy/compose.28001.yml run --rm iptv-rs-m5-update \
  repair-mirrors --output-dir /output --runtime-dir /run/secrets/iptv-rs

# 28000 生产（仅在 owner 批准 Gate A 上生产后使用；仍为 iptv-rs:m8）
docker compose -f deploy/compose.28000.yml run --rm iptv-rs-update \
  rollback --output-dir /output --run-id <run_id> --runtime-dir /run/secrets/iptv-rs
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
- NAS 侧剩余步骤（本轮未执行、未部署、未 push）：① 在 NAS 上 `docker build -t iptv-rs:gate-a`（不要覆盖 `iptv-rs:m8`）；② 确认 `/vol2/1000/docker/iptv-rs/{output,runtime,secrets}` 存在且 `secrets` 权限收紧；③ 确认外部网络 `iptv-v6` 存在且启用 IPv6；④ 用 `docker compose -f deploy/compose.28001.yml run --rm iptv-rs-m5-update` 预跑一轮 update 生成 generation + `candidate-secrets.v1.json`；⑤ `up -d` 启动 28001 并确认两个容器都在 `iptv-v6`、在 healthcheck 窗口内 `/hls/m3u` 与 `[::1]`/IPv4 健康检查/API 正常；⑥ 复跑 H5 验证页与真实电视矩阵后再由 owner 决定 28000 切换到 Gate A（届时才讨论 m8/gate-a 的 tag 与生产 compose 变更）。
