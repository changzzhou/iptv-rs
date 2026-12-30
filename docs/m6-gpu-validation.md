# M6 GPU 优化验证：QSV 硬件解码与 per-channel copy/normalize

日期：2026-12-30  
NAS：`zhouchang@192.168.2.25`，Linux 6.18 x86_64，`/dev/dri/renderD128`（iHD + oneVPL）  
测试端口：`28001`，临时容器 `iptv-rs-gpu-test`；生产 `iptv-rs`（28000）全程未修改。  
镜像：`iptv-rs:gpu`，Alpine 3.24 + ffmpeg **8.1.4**（与当前 `iptv-rs:m6` 同版本）。

## 1. 实现摘要

### 1.1 QSV 完整硬件管线

在 Linux 且 normalize 需要转码时，启动阶段依次做两次 smoke test：

1. `h264_qsv` 编码 smoke（lavfi → QSV 编码）；
2. 用第 1 步生成的小 H.264 样本，执行 `-init_hw_device qsv=hw -hwaccel qsv -hwaccel_output_format qsv`，经 `vpp_qsv=framerate=25:format=nv12` 后再由 `h264_qsv` 编码。

两步都通过时，生产者的 normalize 视频管线为：

```text
-init_hw_device qsv=hw
-hwaccel qsv
-hwaccel_output_format qsv
-i <source>
-vf vpp_qsv=framerate=25:format=nv12
-c:v h264_qsv
-g 75 -bf 0 -forced_idr 1
-force_key_frames expr:gte(t,n_forced*3.000)
```

- framerate/format 转换全部在 QSV 视频内存中完成，**不再使用 `-r 25`，也没有 `hwdownload`/CPU scale**。
- `-g`/`-bf 0`/`-forced_idr 1`/`-force_key_frames` 保留 3s 关键帧对齐；`segment` muxer 仍输出 3s MPEG-TS。
- `-init_hw_device`/`-hwaccel` 只用于视频流；音频统一 CPU 解码并重编码为 AAC 2ch/128k。
- `qsv_hw_decode = false`（TOML）或 `--no-qsv-hw-decode`/`IPTV_RS_QSV_HW_DECODE=false` 可关闭硬解，保留“CPU 解码 + QSV 编码”兼容路径。

### 1.2 回退链

- 启动 smoke 失败：QSV 编码不可用 → `libx264`；QSV 编码可用但硬解路径不可用/被关闭 → `qsv_cpu_decode`（CPU 解码 + `h264_qsv` 编码）。
- 运行时源不兼容硬解（例如 10-bit H.264）：stderr 中的 QSV 解码错误立即触发同源重试，降级为 `qsv_cpu_decode`，不会直接切源或让频道起不来。普通网络/源错误仍走既有候选切换。
- 每个频道 session 重开时会重新尝试硬件管线；单个会话内回退到 CPU 解码后保持到 session 结束。
- 自动 copy 在首个分片前失败时，也会同源重试一次 normalize（保守兜底）。

### 1.3 per-channel copy/normalize 策略

- `--transcode-mode copy`：强制视频 `-c:v copy`（显式运维覆盖）。
- `--transcode-mode normalize`：强制 normalize。
- `--transcode-mode auto`（默认）：**保守按频道判断**。只有该频道全部候选都满足：
  - `video_codec` 可规范化为 H.264/AVC（含 `h264`、`avc1.*`）；
  - 宽高均已知；
  - fps 已知且有限；
  - 所有候选的规范化 codec、宽高、fps 一致（fps 允许 0.01 误差）；
  才对该频道全部候选使用 `-c:v copy`；任一字段缺失或冲突均使用 normalize。音频无论 video copy 还是 normalize 都统一编码 AAC 2ch。
- 更新流水线原本已在 `UpdateCandidate` 中采集 `resolution/fps/video_codec/audio_codec`，但只写入日志；本次新增：
  - `update` 写 `output/data/candidate-metadata.json`（key 为 `stable_result_id`）；
  - `Catalog::load` 恢复候选 metadata；
  - `candidates.json` 也支持 `video_codec`、`audio_codec`、`resolution`/`width`/`height`、`fps` 字段。

## 2. QSV 实际生效证据

- 启动日志：`normalize pipeline selected after decode+encode smoke test encoder="h264_qsv" pipeline="qsv_hw_decode" hardware_decode=true filter="vpp_qsv"`。
- 实测子进程 cmdline（`/proc/<pid>/cmdline`）：

```text
/usr/bin/ffmpeg ... -init_hw_device qsv=hw -hwaccel qsv -hwaccel_output_format qsv -re -i <source> ...
-vf vpp_qsv=framerate=25:format=nv12 -c:v h264_qsv -g 75 -bf 0 -forced_idr 1
-force_key_frames expr:gte(t,n_forced*3.000) -c:a aac -b:a 128k -ac 2 ...
```

- `ffmpeg -loglevel verbose` 对同一参数的单次验证日志：

```text
[vist#0:0/h264] [dec:h264_qsv] Starting thread...
[Parsed_vpp_qsv_0] Use Intel(R) oneVPL to create MFX session with the specified MFX loader
[Parsed_vpp_qsv_0] VPP: input is video memory surface
[Parsed_vpp_qsv_0] VPP: output is video memory surface
[vist#0:0/h264] [dec:h264_qsv] Decoder returned EOF, finishing
```

- `/api/runtime`（归一化模式）：
  - 顶层：`profile="normalize"`, `encoder="h264_qsv"`, `normalize_pipeline="qsv_hw_decode"`, `qsv_hw_decode=true`；
  - 每个活动频道：`profile="normalize"`, `encoder="h264_qsv"`, `hardware_decode=true`, `buffer_occupancy_seconds=6.0`。
- 30fps 输入经硬件 `vpp_qsv=framerate=25` 输出 r_frame_rate/avg_frame_rate 均为 `25/1`；2s segment 列表为 3 个 2.000s 分片，关键帧压力表达式保持生效。

## 3. NAS 并发对比（28001，规范化管线）

### 3.1 方法

- 固定同一套频道和源：`CCTV-1`、`深圳卫视`、`CCTV-13`、`湖南卫视`、`CCTV-2`。
- 测试输出目录复制自生产输出（只读复制，不修改生产）；metadata 从生产 `log/result.jsonl` 生成后放入测试输出 `data/candidate-metadata.json`。
- 两个镜像均使用相同基础镜像/ffmpeg 8.1.4 和同一 NAS：
  - 基线：`iptv-rs:m6`（CPU 解码 + `h264_qsv` 编码，旧 `-r 25`）；
  - 对比：`iptv-rs:gpu`（QSV 解码 + `vpp_qsv` + `h264_qsv`）。
- 两个实例都显式使用 `--transcode-mode normalize`，避免生产配置里的 `copy` 影响对比。
- 在全部流进入 `playing` 后，每 2s 执行一次 `docker stats --no-stream`，共 5 次；`docker stats` 只统计 `iptv-rs-gpu-test` 容器（不包含外部解码校验器）。
- 解码校验在 CPU/内存采样完成后进行：对每个直播 m3u8 执行 `ffmpeg -v error -i http://127.0.0.1:28001/hls/<id>.m3u8 -t 12 -f null -`。

### 3.2 结果

| 并发 | 镜像/管线 | CPU（5 次采样均值 / 中位） | 内存（5 次采样范围） | 容器 PIDs | 采样后 12s 输出解码 |
|---:|---|---:|---:|---:|---|
| 3 路 | `iptv-rs:m6`：CPU 解码 + QSV 编码 | **149.88% / 154.57%** | 665.9–685.9 MiB | 226 | 3/3 rc=0，0 error 行 |
| 3 路 | `iptv-rs:gpu`：QSV 硬解 + QSV 编码 | **41.51% / 41.91%** | 526.1–528.5 MiB | 152 | 3/3 rc=0，0 error 行 |
| 5 路 | `iptv-rs:m6`：CPU 解码 + QSV 编码 | **202.47% / 198.08%** | 1.071–1.079 GiB（最后一次采样 905 MiB） | 367（末次 298） | 5/5 rc=0，0 error 行 |
| 5 路 | `iptv-rs:gpu`：QSV 硬解 + QSV 编码 | **63.05% / 61.14%** | 951–954.6 MiB | 243 | 5/5 rc=0，0 error 行 |

- 3 路：CPU 均值由 149.88% 降到 41.51%（约 **-72.3%**，3.61× 降低），内存由约 679 MiB 降到约 527 MiB（约 **-22.3%**）。
- 5 路：CPU 均值由 202.47% 降到 63.05%（约 **-68.9%**，3.21× 降低），稳态内存由约 1.07 GiB 降到约 953 MiB（约 **-11.2%**）。
- 5 路对比最终采样中，5 个活动频道全部为 `state=playing`、`profile=normalize`、`encoder=h264_qsv`、`hardware_decode=true`、`switch_count=0`；cmdline 均含 `-init_hw_device qsv=hw -hwaccel qsv -hwaccel_output_format qsv`、`vpp_qsv=framerate=25:format=nv12`、`h264_qsv`、`-g 75 -bf 0 -forced_idr 1`，无旧 `-r 25`。

> 注意：这些数字是“纯服务容器”对比（外部解码校验不计入容器 CPU）；`docs/m5-validation.md` 的 184%/204% 历史数字包含同容器内测试解码器，不能直接与上表混算。上表基线与优化组使用同一方法，因此前后可比。

## 4. 运行时兼容回退验证

用 NAS 本机生成 18s 的 **10-bit H.264**（`yuv420p10le`）HLS 源，通过临时 HTTP 服务喂给 `iptv-rs:gpu`：

1. 初次使用 `qsv_hw_decode`；ffmpeg 输出 `Error querying IO surface: unsupported (-3)` / `dec:h264_qsv ... Decoding error`；
2. channel actor 捕获到 QSV 硬件解码错误，记录 `QSV hardware decode reported a source error; retrying same source with CPU decode`；
3. 同源重试 `qsv_cpu_decode`，请求返回 HTTP 200；
4. 运行态实测 `profile="normalize"`, `encoder="h264_qsv"`, `hardware_decode=false`，实测 ffmpeg 进程无 `-hwaccel`、有 `-r 25` 且 `-c:v h264_qsv`。

结论：10-bit 等 QSV 源不支持场景会自动降级到 CPU 解码 + QSV 编码，不会因硬解失败而无法起播；QSV 编码本身不可用时，启动 smoke test 会直接选 `libx264`。

## 5. auto copy 策略验证

在测试 catalog（235 个候选；185 个有测速 metadata）上，conservative 规则选出 10 个 copy 资格频道（其中包含多候选频道 `河南卫视` 5 个、`海南卫视` 3 个）。

使用 `--transcode-mode auto` 启动测试实例，实际请求验证：

- `河南卫视`：`state=playing`, `profile="copy"`, `encoder="copy"`, `switch_count=0`；
- `海南卫视`：`state=playing`, `profile="copy"`, `encoder="copy"`, `switch_count=0`。

字段缺失或候选间 codec/分辨率/fps 不一致时，频道会落到 `normalize`。生产 `config.ini` 当前是 `rtmp_transcode_mode = copy`（显式强制 copy）；若要在 28000 使用本策略，需要部署时显式设置 `IPTV_RS_TRANSCODE_MODE=auto`（或改配置并获 owner 批准）。

## 6. 构建与部署步骤

1. 从包含本变更的分支构建镜像：

```bash
git archive HEAD | gzip | ssh zhouchang@192.168.2.25 \
  'mkdir -p /vol2/1000/docker/iptv-rs-gpu-src && tar -xzf - -C /vol2/1000/docker/iptv-rs-gpu-src'
# NAS 上（docker 需要 sudo）
sudo docker build -t iptv-rs:gpu /vol2/1000/docker/iptv-rs-gpu-src
```

2. 先在 28001 并行验证，挂载 `/dev/dri`、video/render 组（44/105）和独立输出/runtime：

```bash
sudo docker run -d --name iptv-rs-gpu-28001 \
  -p 28001:28001 --device /dev/dri --group-add 44 --group-add 105 \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  -v /vol2/1000/docker/iptv-rs/runtime-gpu:/runtime \
  -e IPTV_RS_RUNTIME_DIR=/runtime \
  -e IPTV_RS_TRANSCODE_MODE=auto \
  -e IPTV_RS_UPDATE_STARTUP=false \
  iptv-rs:gpu serve --output-dir /output --config-dir /config \
  --listen 0.0.0.0:28001 --public-url http://home.lan:28001
```

3. 首次启用 auto copy 前，先用新二进制跑一轮 `update`，确保输出目录产生 `data/candidate-metadata.json`；旧目录没有该文件时 auto 会安全地全部 normalize。

4. 切换 28000 前需 owner 批准，按 `deploy/README.md` §6 操作，使用新镜像和独立 `runtime-prod`；若不显式设置 `IPTV_RS_TRANSCODE_MODE=auto|normalize`，生产配置的 `rtmp_transcode_mode=copy` 仍保持强制 copy。回滚仍是停止新容器并 `docker start iptv-api`。

5. 验收观测：

```bash
sudo docker logs iptv-rs 2>&1 | grep -E 'normalize pipeline|hardware_decode|vpp_qsv'
sudo docker exec iptv-rs wget -qO- http://127.0.0.1:28001/api/runtime
# 检查活动 ffmpeg 子进程：应含 -init_hw_device qsv=hw -hwaccel qsv -hwaccel_output_format qsv，
# 且硬件路径无 -r 25 / 无 hwdownload。
```

## 7. 清理与生产保护

- 验证完成后已停止并删除临时 `iptv-rs-gpu-test` 容器；临时 HLS HTTP 服务已停止；测试输出/runtime 与 `/tmp` 测试文件已清理。
- 28000 的 `iptv-rs` 容器、配置和生产输出未改动。
- 遗留风险：metadata 目前只记录 codec/宽高/fps，不记录 H.264 profile/SPS/PPS；auto copy 采用保守规则但无法消除所有跨源客户端差异。显式 copy 仍是运维覆盖选项，长期可在 metadata 中补 profile/pix_fmt 或做首片兼容探测。
