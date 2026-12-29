# iptv-rs 28001 并行验证

此目录用于在飞牛 NAS 上并行验证 M2/M5-lite。示例只读取生产 `config/` 和 `output/`，不会修改 28000 的生产容器、配置或输出。

## 1. 传源码并构建镜像

在开发机仓库根目录：

```bash
git archive HEAD | gzip | ssh zhouchang@192.168.2.25 \
  'mkdir -p /vol2/1000/docker/iptv-rs-src && tar -xzf - -C /vol2/1000/docker/iptv-rs-src'
```

在 NAS 上（docker 需要 sudo）：

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' \
  docker build -t iptv-rs:m2 /vol2/1000/docker/iptv-rs-src

mkdir -p /vol2/1000/docker/iptv-rs/runtime
```

## 2. 启动 28001 容器

### 方式 A：docker run（与实测一致）

```bash
printf '%s\n' "$DOCKER_SUDO_PASSWORD" | sudo -S -p '' docker run -d \
  --name iptv-rs-m2 \
  --restart=no \
  -p 28001:28001 \
  --device /dev/dri \
  --group-add 44 \
  --group-add 105 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/jellyfin/iptv-api/output:/output:ro \
  -v /vol2/1000/docker/iptv-rs/runtime:/runtime \
  -e IPTV_RS_RUNTIME_DIR=/runtime \
  -e IPTV_RS_FFMPEG_PATH=/usr/bin/ffmpeg \
  -e IPTV_RS_FFPROBE_PATH=/usr/bin/ffprobe \
  iptv-rs:m2 serve \
  --output-dir /output \
  --config-dir /config \
  --listen 0.0.0.0:28001 \
  --public-url http://home.lan:28001
```

### 方式 B：docker compose

```bash
cd /vol2/1000/docker/iptv-rs-src
sudo docker compose -f deploy/compose.28001.yml up -d
```

## 3. 验证

```bash
curl -sS -o /dev/null -w '%{http_code}\n' http://home.lan:28001/hls/m3u
curl -sS http://home.lan:28001/m3u | grep -o 'http://home.lan:[0-9]*/hls/' | sort -u
curl -sS http://home.lan:28001/api/rtmp/runtime | jq .
sudo docker stats --no-stream iptv-rs-m2
sudo docker logs --tail 100 iptv-rs-m2
```

## 4. 停止与回滚

并行验证不会影响 28000；回滚只需停止并删除 28001 实例：

```bash
sudo docker stop iptv-rs-m2
sudo docker rm iptv-rs-m2
```

如果使用 compose：

```bash
sudo docker compose -f /vol2/1000/docker/iptv-rs-src/deploy/compose.28001.yml down
```

需要时再删除独立运行目录：

```bash
sudo rm -rf /vol2/1000/docker/iptv-rs/runtime
```

始终保留生产 `iptv-api` 容器和 28000 端口不变；确认 28001 验证通过前不要修改生产 compose 或挂载。
