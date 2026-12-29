# iptv-rs M5：28001 并行验证与 28000 生产切换

本目录给出两套 compose 样例：

- `deploy/compose.28001.yml`：28001 并行验证实例（`iptv-rs-m5`），不触碰 28000 生产。
- `deploy/compose.28000.yml`：28000 生产切换样例（`iptv-rs`），**只写文件、不自动上线**，必须 owner 批准后手工执行。

约定：

- 镜像：`iptv-rs:m5`（包含 M3 更新流水线与 M4 EPG/台标/调度/API；本次新增 `/ipv4`、`/ipv6` 兼容路由，默认测速并发 16）。
- 28001：输出 `/vol2/1000/docker/iptv-rs/output`，runtime `/vol2/1000/docker/iptv-rs/runtime`。
- 28000：输出 `/vol2/1000/docker/iptv-rs/output-prod`，runtime `/vol2/1000/docker/iptv-rs/runtime-prod`，config 与旧服务同一份（只读挂载 `/vol2/1000/docker/jellyfin/iptv-api/config:/config:ro`）。
- 始终保留生产 `iptv-api` 容器、镜像与配置，切换前不要删除；不可修改生产 `config/` 或旧 `output/`。

## 1. 同步源码并构建镜像

在开发机仓库根目录：

```bash
# 可选：备份 NAS 上旧的 M2 源码
ssh zhouchang@192.168.2.25 'rm -rf /vol2/1000/docker/iptv-rs-src.bak-m2 && mv /vol2/1000/docker/iptv-rs-src /vol2/1000/docker/iptv-rs-src.bak-m2 2>/dev/null || true'
git archive HEAD | gzip | ssh zhouchang@192.168.2.25 \
  'mkdir -p /vol2/1000/docker/iptv-rs-src && tar -xzf - -C /vol2/1000/docker/iptv-rs-src'
```

在 NAS 上（docker 需要 sudo）：

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' \
  docker build -t iptv-rs:m5 /vol2/1000/docker/iptv-rs-src

mkdir -p /vol2/1000/docker/iptv-rs/runtime /vol2/1000/docker/iptv-rs/output
```

无需给 Dockerfile 增加 apk 包（现有 `musl-dev` + `ffmpeg` + `intel-media-driver` + `onevpl-intel-gpu` 已覆盖 M3/M4 依赖）。

## 2. 预跑一轮完整 update

`config.ini`/`user_config.ini` 已是 `speed_test_mode = full`、`open_epg = True`，`update` 默认 `speed_test_limit=0` 时并发 16（可用 `--concurrency N` 覆盖；完整运行约 16–17 分钟）。

28001 验证用输出：

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker run --rm \
  --name iptv-rs-m5-update \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28001 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  iptv-rs:m5 update --config-dir /config --output-dir /output --mode full
```

> `PUBLIC_URL` 决定 `result.m3u` / `hls.txt` / `hls.m3u` / `epg.xml` 中的对外地址；28001 用 `http://home.lan:28001`，28000 用 `http://home.lan:28000`。

如果 NAS 上还留着旧 M5-lite 的 `iptv-rs-m2` 容器（也占 28001），启动 m5 前先停掉：

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker rm -f iptv-rs-m2
```

## 3. 启动 28001 并行验证

方式 A（与实测一致，docker run）：

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker run -d \
  --name iptv-rs-m5 \
  --restart=no \
  -p 28001:28001 \
  --device /dev/dri \
  --group-add 44 \
  --group-add 105 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  -v /vol2/1000/docker/iptv-rs/runtime:/runtime \
  -e TZ=Asia/Shanghai \
  -e PUBLIC_URL=http://home.lan:28001 \
  -e IPTV_RS_RUNTIME_DIR=/runtime \
  -e IPTV_RS_FFMPEG_PATH=/usr/bin/ffmpeg \
  -e IPTV_RS_FFPROBE_PATH=/usr/bin/ffprobe \
  -e IPTV_RS_UPDATE_STARTUP=false \
  iptv-rs:m5 serve \
  --output-dir /output \
  --config-dir /config \
  --listen 0.0.0.0:28001 \
  --public-url http://home.lan:28001
```

方式 B（compose，等价于上面）：

```bash
cd /vol2/1000/docker/iptv-rs-src
sudo docker compose -f deploy/compose.28001.yml up -d
```

> 生产配置 `update_startup=True`；验证实例已手工预跑 update，compose 用 `IPTV_RS_UPDATE_STARTUP=false` 覆盖，避免启动瞬间再次触发全量更新。调度器仍按 `update_interval=12h` 运行。

## 4. 验证 28001

```bash
# 状态与常规端点
for p in /m3u /hls/m3u /txt /epg/epg.xml /epg/epg.gz /logo/CCTV-1.png /log/result /log/speed-test; do
  curl -sS -o /dev/null -w "$p %{http_code} %{content_type}\n" "http://home.lan:28001$p"
done
# 分协议兼容路由（新增；没有对应 ipv6 输出时应为 404）
for p in /ipv4 /ipv4/m3u /ipv4/txt /hls/ipv4 /hls/ipv4/m3u /hls/ipv4/txt \
         /ipv6 /ipv6/m3u /ipv6/txt /hls/ipv6 /hls/ipv6/m3u /hls/ipv6/txt; do
  curl -sS -o /dev/null -w "$p %{http_code} %{content_type}\n" "http://home.lan:28001$p"
done
# 确认 M3U 内地址使用 28001
curl -sS http://home.lan:28001/hls/m3u | head -3
# 运维 API 仅 loopback（宿主机/公网为 403）：在容器内查询
sudo docker exec iptv-rs-m5 wget -qO- http://127.0.0.1:28001/api/runtime | jq '{encoder,profile,active_count,available_slots}'
sudo docker stats --no-stream iptv-rs-m5
sudo docker logs --tail 100 iptv-rs-m5
```

起播冒烟：从 `hls.m3u` 取一个 `/hls/<id>.m3u8`，等首个 playlist 返回后确认 `#EXT-X-TARGETDURATION`、初始 2 个分片（hold-back 6s）与 `buffer_occupancy_seconds=6.0`；再用 ffmpeg 拉 30s 解码 0 error。

## 5. 停止 28001 / 回滚

```bash
sudo docker stop iptv-rs-m5 && sudo docker rm iptv-rs-m5
# 或
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml down
```

清理验证输出（可选，不影响 28000）：`sudo rm -rf /vol2/1000/docker/iptv-rs/output /vol2/1000/docker/iptv-rs/runtime`。

## 6. 28000 生产切换（仅样例；需 owner 批准）

> 以下步骤不要擅自执行。旧 `iptv-api` 容器保持“停止但保留”，确保 5 分钟内可回滚。

### 6.1 前置检查

1. 28001 验证通过（`docs/m5-validation.md` 与实际 TV 并行观察）。
2. 确认没有宿主机进程/其它容器直接读取旧输出目录 `/vol2/1000/docker/jellyfin/iptv-api/output`（例如 `jellyfin` compose 里有该挂载）；若有，先决定改指向 `output-prod` 或保留只读共享。
3. 备份生产 compose 与配置（只读复制，不改原文件）：
   ```bash
   cp /vol2/1000/docker/jellyfin/docker-compose.yaml /vol2/1000/docker/jellyfin/docker-compose.yaml.bak-$(date +%Y%m%d-%H%M)
   ```
4. 记录旧容器/镜像：`sudo docker ps -a --filter name=iptv-api`、`sudo docker images iptv-api-qsv:20261228`。
5. 确认 28000 只被 `iptv-api` 占用。

### 6.2 预跑生产输出（不停 28000）

```bash
mkdir -p /vol2/1000/docker/iptv-rs/output-prod /vol2/1000/docker/iptv-rs/runtime-prod
sudo docker run --rm --name iptv-rs-prod-update \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28000 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output-prod:/output \
  iptv-rs:m5 update --config-dir /config --output-dir /output --mode full
```

### 6.3 切换

```bash
# 1) 停止旧容器（不删除，保留回滚）
sudo docker stop iptv-api
# 2) 用 iptv-rs 接管 28000（compose 监听容器内 28001，宿主 28000）
cd /vol2/1000/docker/iptv-rs-src
sudo docker compose -f deploy/compose.28000.yml up -d
# 3) 验证
curl -sS -o /dev/null -w '%{http_code} %{content_type}\n' http://home.lan:28000/hls/m3u
curl -sS http://home.lan:28000/hls/m3u | head -3
sudo docker exec iptv-rs wget -qO- http://127.0.0.1:28001/api/runtime | jq '{encoder,profile,active_count}'
```

验收：`/m3u`、`/hls/m3u`、`/txt`、`/epg/epg.xml`、`/epg/epg.gz`、`/logo/CCTV-1.png`、`/ipv4/m3u`、`/hls/ipv4/m3u` 均 200 且 content-type 正确；起播一个频道并确认 `encoder=h264_qsv`、hold-back=6s。

### 6.4 回滚（≤5 分钟）

```bash
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28000.yml down
sudo docker start iptv-api
curl -sS -o /dev/null -w '%{http_code}\n' http://home.lan:28000/m3u
```

`iptv-rs` 的 `output-prod/` 与 `runtime-prod/` 保留，不覆盖生产旧 `output/`；回滚后旧 `iptv-api` 及旧输出完好。

### 6.5 稳定后的清理

稳定运行 7 天并获 owner 确认后，再按 `DESIGN.md` §4.2 清理旧 `iptv-api` 容器/镜像、Nginx、`patch/*`；清理前保留 compose 备份。切换当天不要删除旧容器或旧 output。

### 6.6 注意

- `compose.28000.yml` 默认未设置 `IPTV_RS_UPDATE_STARTUP`，沿用配置里的 `True`（与旧 `iptv-api` 重启即更新一致）。如果在 6.2 已预跑 update 且希望切换瞬间不立刻再跑一轮，可在 compose 中启用 `IPTV_RS_UPDATE_STARTUP: "false"`。
- `PUBLIC_URL` 必须为 `http://home.lan:28000`，否则 M3U/EPG/logo 会指到 28001。
- QSV 在验证中出现 `incompatible video parameters (5)` 告警但输出可解码；切换后关注 `docker logs iptv-rs` 与真实 TV 长时播放，异常时按 6.4 回滚。
