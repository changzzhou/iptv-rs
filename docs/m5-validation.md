# M5 并行验证记录（NAS 28001）

> 日期：2026-12-30 01:28–02:20 CST（UTC 2026-12-29 17:28–18:20）
> 代码：`368b7b6`（main，M1–M4 + M5-lite）+ `888ab26`（本次修复 `src/catalog` 重复 URL 不同 header 的 ID 还原）
> 镜像：`iptv-rs:m5` = `sha256:6881704f73a0726bb2f4a29a305cca7d1660745f5930bd4f5036b430d7ce450f`（207 MB，2026-12-30 02:13 CST）
> 结论：**核心链路（full update、28001 起播/QSV/hold-back/并发/EPG/logo/API）验证通过，具备进入 28000 切换评审的条件；但切换前建议先处理下文的 4 个非阻塞项。28000 生产 `iptv-api` 全程未改动。**

## 1. 环境、同步与构建

| 项 | 结果 |
|---|---|
| 开发机 | `changzzhou/iptv-rs-m5` 工作区，基于 main `368b7b6` |
| NAS 源码目录 | `/vol2/1000/docker/iptv-rs-src`（旧 M2 源码备份为 `/vol2/1000/docker/iptv-rs-src.bak-m2`） |
| 同步方式 | `git archive HEAD \| gzip \| ssh … tar -xzf - -C /vol2/1000/docker/iptv-rs-src` |
| 构建 | `sudo docker build -t iptv-rs:m5 /vol2/1000/docker/iptv-rs-src` |
| 构建耗时 | 首次构建（M4 新增依赖从 crates.io 下载并全量编译）约 4 分钟；catalog 修复后增量重建约 2.5 分钟 |
| Dockerfile 改动 | **无需新增 apk 包**；现有 `musl-dev` + `ffmpeg` + `intel-media-driver` + `onevpl-intel-gpu` 即可构建/运行 |
| 旧 28001 容器 | `iptv-rs-m2` 已 `docker rm -f`；旧镜像 `iptv-rs:m2`（`d333b11fe800`）保留用于回滚 |
| 28000 生产 | `iptv-api`（`iptv-api-qsv:20261228`）未改动，验证期间保持运行，`/m3u` 200 |

## 2. 完整 update（full 模式 + EPG）

命令（输出到独立目录 `/vol2/1000/docker/iptv-rs/output`，config 只读）：

```bash
sudo docker run --name iptv-rs-m5-update \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28001 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  iptv-rs:m5 update --config-dir /config --output-dir /output --mode full
```

### 2.1 耗时

| 项 | 值 |
|---|---|
| 开始 | 2026-12-30 01:32:49.823 CST（17:32:49.823Z） |
| 结束 | 2026-12-30 01:59:27.103 CST（17:59:27.103Z） |
| **总耗时** | **26 分 37 秒**（exit 0，`run_state.json` = `completed`，`run_id=1798565569896-1-0`） |
| 旧 `iptv-api` 基线 | 约 14 分钟（EPG 21:53 → result 22:07） |
| 结构分解 | EPG 抓取/解析 12.5s（01:32:50.8 → 01:33:03.3）；其余 ≈26 分钟为订阅抓取 + 2774 候选 full 测速 + 输出 |

**耗时差异原因**：配置 `speed_test_limit=0` 时 Rust 默认并发 10；旧 Python `performance_mode=auto` 在 12 核/31 GB 机器上解析为 `fast`，HTTP 并发为 16（`iptv-api/utils/performance.py:123-125`）。且本次 `timeout` 1648 个（旧 940 个），单候选最长 10s 超时。按 `--concurrency 16` 估算可回落到约 16–17 分钟。属于性能调优项，不是正确性问题，本轮未改默认值。

### 2.2 产物与数量

`update` 退出打印：`channels=68 urls=215 hls_urls=215 unmatched=11784 sources=10`（9 个源成功；1 个失败：`https://raw.githubusercontent.com/Guovin/iptv-database/master/result.txt`，旧生产日志中同样是失败的）。

| 产物 | 大小 | 数量/检查 |
|---|---:|---|
| `result.txt` | 16,419 B | 5 个分类、**68 频道、215 条 URL** |
| `result.m3u` | 48,700 B | 215 个 `#EXTINF` |
| `hls.txt` | 14,488 B | 68 频道、215 条 `/hls/<id>.m3u8` |
| `hls.m3u` | 46,769 B | 215 个 `#EXTINF`，全部 `http://home.lan:28001/hls/…` |
| `ipv4/{result,hls}.{txt,m3u}` | 16,419 / 14,488 / 48,700 / 46,769 B | 68 频道、215 条（与顶层一致） |
| `ipv6/` | — | **未生成**：285 个 IPv6 字面量候选全部失败（232 timeout + 53 unreachable；多为运营商内网 IPv6 地址） |
| `epg/epg.xml` | 677,084 B | **65 channels、4335 programmes、59 `<icon>`** |
| `epg/epg.gz` | 64,118 B | gzip 合法，gzip header `mtime=0`（确定性），解压 = 677,084 B = epg.xml |
| `epg/status.json` | 489 B | completed，sources 1/1，raw 101 ch/7573 prog，unmatched 36 ch/3098 prog，filtered_by_window 140，errors [] |
| `log/speed_test.log` / `.jsonl` | 516,474 / 1,214,955 B | **2774 条测速**：valid 168、filtered_speed 47、filtered_resolution 52、timeout 1648、unreachable 859 |
| `log/result.log` / `.jsonl` | 31,164 / 76,777 B | 168 条 valid（过滤后） |
| `log/statistic.log` / `.jsonl` | 8,015 / 27,829 B | 79 行频道统计 |
| `log/unmatch.log` / `.jsonl` | 1,626,175 / 2,496,177 B | 10000 条（上限截断） |
| `log/subscribe/` | 9 个文件 | 10 个订阅源中 9 个有内容（Guovin 源失败） |
| `log/log.log` | 76 B | `run_id=… status=completed channels=68 urls=215 hls_urls=215` |
| `data/run_state.json` / `data/catalog.reload` | 91 / 18 B | completed / `run_id` |
| `log/runtime.jsonl` | 159 B | 1 条 `update.completed` 事件（68 ch / 215 urls） |

### 2.3 与旧 28000 产出的差异（同配置、只读对比）

| 指标 | 旧 28000（iptv-api） | 新 28001（iptv-rs m5） | 差异 |
|---|---:|---:|---|
| result.txt 频道 / URL | 58 / 144 | **68 / 215** | +10 频道、+71 URL |
| hls 唯一 ID 数 | 144 | **212** | 与旧 ID 重叠 117 |
| 频道集合 | — | — | 新增 11：世界地理、凤凰卫视、女性时尚、宁夏卫视、山西卫视、海南卫视、电视指南、翡翠台、重庆卫视、青海卫视、高尔夫网球；缺失 1：风云音乐 |
| URL 集合 | 143 唯一 | 211 唯一 | 重叠 116；仅新 95；仅旧 27 |
| 测速条目 | 2749 | 2774 | 有效 67→168；速率过滤 404→47；分辨率过滤 36→52；超时 940→1648；不可用 1302→859 |
| EPG channels / programmes / icons | 65 / 4475 / 0 | 65 / 4335 / 59 | 节目源刷新窗口差异；新增本地 logo `<icon>` |
| `ipv4/` | 56 ch / 139 URL | 68 ch / 215 URL | 与顶层一致 |
| `ipv6/` | 52 ch / 88 URL（多为域名/IPv4 分类产物） | 无（0 可达 IPv6 源） | 见 §5 |
| 结果质量 | — | — | 所有选中候选满足 `min_speed=0.7` 与 `resolution_speed_map`（1080p≥0.9 / 720p≥0.6）；每频道 ≤5 条 |

其他已核对点：

- **黑名单**：74 条规则，选中 URL 命中 1 条 `120.211.62.180:8000`，对应 URL 同时是 `whitelist.txt` 第 17 行的 `CCTV-5+` 条目（白名单置前、绕过黑名单）；旧 28000 结果中同样存在该 URL，属于预期行为。
- **重复 URL**：`东方卫视` 有 2 条相同的 `http://bp-resource-dfl.bestv.cn/155/3/video.m3u8`，一条带 `#EXTVLCOPT:http-user-agent=AptvPlayer-UA`、一条不带，`stable_result_id` 不同（按 `(url, headers)` 去重，符合设计）。
- **台标**：`/config/logo` 共 65 个本地 PNG。新频道中 5 个无本地 PNG（世界地理、女性时尚、宁夏卫视、电视指南、高尔夫网球），`result.m3u` 的 `tvg-logo` 回退到配置的 `logo_url=http://home.lan:28000/logo/…`（210 个 28001 + 5 个 28000）；EPG 中 59 个 `<icon>` 均指 28001。
- **共享 legacy ID**：`凤凰中文` 与 `凤凰卫视` 共用 3 个相同 URL，产生 3 个相同 `/hls/<id>.m3u8`；catalog 把 legacy ID 映射到首个频道（凤凰中文），启动日志有 3 条 `legacy id already maps to another channel`。
- **未命中**：11784 条（与旧生产 unmatch 量级一致；`unmatch.jsonl` 上限 10000）。
- **“风云音乐”缺失**：模板频道存在但本次所有候选均未通过测速/分辨率为 0 有效，属源质量波动。

## 3. 28001 serve 端到端验证

容器（保留运行中）：

```bash
sudo docker run -d --name iptv-rs-m5 --restart=no \
  -p 28001:28001 --device /dev/dri --group-add 44 --group-add 105 \
  -v /vol2/1000/docker/jellyfin/iptv-api/config:/config:ro \
  -v /vol2/1000/docker/iptv-rs/output:/output \
  -v /vol2/1000/docker/iptv-rs/runtime:/runtime \
  -e TZ=Asia/Shanghai -e PUBLIC_URL=http://home.lan:28001 \
  -e IPTV_RS_RUNTIME_DIR=/runtime \
  -e IPTV_RS_FFMPEG_PATH=/usr/bin/ffmpeg \
  -e IPTV_RS_FFPROBE_PATH=/usr/bin/ffprobe \
  -e IPTV_RS_UPDATE_STARTUP=false \
  iptv-rs:m5 serve --output-dir /output --config-dir /config \
  --listen 0.0.0.0:28001 --public-url http://home.lan:28001
```

> `IPTV_RS_UPDATE_STARTUP=false` 仅用于验证期固定输出：生产配置 `update_startup=True`，若不覆盖，重启 `serve` 会立刻触发一轮约 26 分钟的全量更新。调度器仍启用（`open_update=True`, `update_interval=12h`，`next_run_at=2026-12-30 14:05 CST`）。

启动日志（`docker logs iptv-rs-m5`）：

- `normalize encoder selected after smoke test encoder="h264_qsv"`
- `channel registry initialized channels=68 candidates=212 max_streams=20 runtime_dir=/runtime`
- 3 条 `legacy id already maps to another channel`（凤凰中文/凤凰卫视共享 ID）
- 修复后**没有** `skipping candidate whose stable_result_id does not match hls.txt`

### 3.1 端点与 content-type

| 端点 | 状态 | Content-Type | 大小 | 耗时（NAS 本机 curl） |
|---|---:|---|---:|---:|
| `/m3u` | 200 | `application/vnd.apple.mpegurl; charset=utf-8` | 48,700 B | 6.1 ms |
| `/hls/m3u` | 200 | `application/vnd.apple.mpegurl; charset=utf-8` | 46,769 B | 4.9 ms |
| `/txt` | 200 | `text/plain; charset=utf-8` | 16,419 B | 0.5 ms |
| `/content` | 200 | `text/plain; charset=utf-8` | 48,700 B | 1.7 ms |
| `/epg/epg.xml` | 200 | `text/xml; charset=utf-8` | 677,084 B | 2.1 ms |
| `/epg/epg.gz` | 200 | `application/gzip` | 64,118 B | 0.8 ms |
| `/logo/CCTV-1.png` | 200 | `image/png` | 10,923 B | 0.5 ms |
| `/logo/%E4%B8%9C%E6%96%B9%E5%8D%AB%E8%A7%86.png` | 200 | `image/png` | 25,994 B | 4.1 ms |
| `/log/result` | 200 | `text/plain; charset=utf-8` | 31,164 B | 0.7 ms |
| `/log/speed-test` | 200 | `text/plain; charset=utf-8` | 516,474 B | 1.0 ms |
| `/log/statistic` | 200 | `text/plain; charset=utf-8` | 8,015 B | 0.7 ms |
| `/log/result?format=jsonl` | 200 | `application/x-ndjson` | 76,777 B | 1.0 ms |
| `/stat` | 200 | `application/xml; charset=utf-8` | 47 B | 0.5 ms |
| `/api/health`、`/api/runtime`（非 loopback） | 403 | `application/json` | 112 B | 按设计仅 loopback |
| `/api/health`、`/api/runtime`（容器内 loopback） | 200 | `application/json` | — | 见 §3.4 |
| `/ipv4`、`/ipv6`、`/hls/ipv4/m3u` | 404 | `application/json` | — | **路由未实现（见 §5）** |
| `/logo/../config.ini` | 404 | `application/json` | — | 路径穿越已拒绝 |

头部/内容核对：`/m3u` 的 `x-tvg-url="http://home.lan:28001/epg/epg.gz"`，215 条 `#EXTINF`；`/hls/m3u` 全部为 `http://home.lan:28001/hls/<24hex>.m3u8`；`/epg/epg.xml` 65 频道/4335 节目；`/epg/epg.gz` 解压后与 `epg.xml` 字节一致；`/logo/CCTV-1.png` 为合法 PNG（10,923 B）。

### 3.2 起播、hold-back、TARGETDURATION（最终镜像实测）

| 频道 | 冷启动首请求到 200 | 首个 playlist | TARGETDURATION | 初始发布分片 | +6s 后 | `/api/runtime` |
|---|---:|---|---:|---:|---:|---|
| CCTV-1 | 12.60 s | 2 片（3.021s + 3.000s = 6.02s） | 4 | 2（hold-back 6s） | 4 片 | playing, h264_qsv, buffer=6.0s |
| 深圳卫视 | 12.60 s | 2 片（6.02s） | 4 | 2 | 4 片 | playing, h264_qsv, buffer=6.0s |
| CCTV-13 | 12.60 s | 2 片（6.02s） | 4 | 2 | 4 片 | playing, h264_qsv, buffer=6.0s |
| 湖南卫视 | 11.90 s\* | 2 片（3.000s + 3.000s = 6.00s） | 3 | 2 | 4 片 | playing, h264_qsv, buffer=6.0s |

- \* CCTV-1/深圳卫视/CCTV-13 为最终镜像（`888ab26`）实测；湖南卫视取自同轮输出、修复前镜像的对应用例（仅 `src/catalog` 加载逻辑不同，HLS 管线一致）。
- 暖启动（已存在的流）playlist 响应 0.7–1.4 ms；`MEDIA-SEQUENCE` 递增（CCTV-1 在窗口滚动后为 5）。CCTV-1 在 idle 回收后重新起播时 `MEDIA-SEQUENCE=58`（沿用上次编号、不回退），首个 playlist 仍为 2 片（hold-back 6s），窗口内约 8–10 片（`playlist_window_seconds=60`）。
- 初始 2 片 = `startup_min_segments=4` − `holdback_seconds=6`（2×3s），`/api/runtime.buffer_occupancy_seconds=6.0`，与 `holdback_seconds=6` 一致；无 `#EXT-X-DISCONTINUITY`（初始及未切换时）。
- 冷启动 ~12s 与“4 个 3s 分片就绪 + ffmpeg 初始化”一致（`startup_min_segments=4`, `segment_seconds=3`）。

### 3.3 QSV 与单分片

- `/api/runtime`：`encoder="h264_qsv"`，`profile="normalize"`；每个播放中的流 `encoder="h264_qsv"`。
- 生产者 ffmpeg 实参（`/proc/<pid>/cmdline`）：`-c:v h264_qsv -g 75 -bf 0 -forced_idr 1 -r 25 -force_key_frames expr:gte(t,n_forced*3.000) -c:a aac -b:a 128k -ac 2 -f segment -segment_time 3.000000 -segment_time_delta 0.05 -reset_timestamps 1`。
- 容器日志有 VAAPI/iHD 初始化（`/usr/lib/dri/iHD_drv_video.so`、`va_openDriver() returns 0`）。
- QSV 每次起流会打印 `[h264_qsv] Warning during encoding: incompatible video parameters (5)`，但编码继续、输出可正常解码（见下），属非致命告警。
- 取 `深圳卫视` 首个分片：`200`，`content-type: video/mp2t`，`cache-control: no-cache`，`accept-ranges: bytes`，大小 1,357,360 B；`ffprobe` = H.264 1920×1080 + AAC 48 kHz 双声道；整片 `ffmpeg -f null -` 解码 **0 错误**。

### 3.4 30s 解码、并发与 API 响应

- **单路 30s 解码**（CCTV-1，暖流）：`ffmpeg -v error -i http://127.0.0.1:28001/hls/2db641…m3u8 -t 30 -f null -` → `rc=0`，**error 行 0**，耗时 24.45 s（窗口内已有 ~60s 缓冲，因此快于实时 30s）。
- **5 路并发**（CCTV-1、深圳卫视、CCTV-13、湖南卫视、CCTV-2 同时 `-t 20 -f null -`）：
  - `/api/runtime`：`active_count=5`、`starting_count=0`、`available_slots=15`、全部 `state=playing`、`encoder=h264_qsv`、`buffer_occupancy_seconds=6.0`；`recent_switches=0`、各流 `switch_count=0`。
  - 解码结果：5/5 `rc=0`；4 路 0 error 行；湖南卫视 1 行 `[null] Application provided invalid, non monotonically increasing dts to muxer in stream 1: 15360 >= 15360`（分段边界时间戳，输出仍完整可解），另生产者启动时 1 条输入 AAC decoder 告警（`Error submitting packet to decoder: Invalid data found`，随后恢复）。深圳卫视生产者发生一次同源重启（generation 1→2），无自动切源。
  - 资源（`docker stats --no-stream`，含 5 个测试解码器）：CPU **204.29%**（12 核）、内存 **1.08 GiB / 31.1 GiB**、PIDs 374（含线程）、网络 447 MB / 64.6 MB、块 I/O 7.1 MB / 91.2 MB。
  - API 延迟（并发期间，各 20 次）：`/m3u` avg 2.0 ms / p95 2.6 ms；`/hls/m3u` avg 2.3 ms / p95 3.4 ms；`/txt` avg 1.2 ms；`/epg/epg.xml` avg 2.6 ms；`/log/result` avg 0.8 ms；容器内 loopback `/api/runtime` 20 次总 0.103 s，**avg 5.1 ms**（3 路并发时 30 次 avg 4.6 ms）。管理接口未被流阻塞。
- **idle 回收**：最后访问后约 60 s，`active_count=0`、`available_slots=20`，`ps` 中仅剩 `iptv-rs serve`，无 ffmpeg/zombie；`/runtime/hls` 留下空频道目录。

## 4. 本次修复的 bug

**修复：`src/catalog/mod.rs` 重复 URL + 不同 header 的 ID 还原**（提交 `888ab26`）

- 现象：首次用新 output 启动 serve 时日志出现
  `skipping candidate whose stable_result_id does not match hls.txt channel=东方卫视 expected_id=e849196b… computed_id=e7a5bcbf… url=http://bp-resource-dfl.bestv.cn/155/3/video.m3u8`，结果 `东方卫视` 带 `AptvPlayer-UA` 的那条候选被丢弃（catalog candidates=211）。
- 原因：`parse_result_m3u_headers` 用 `HashMap<url, headers>` 去重，同一 URL 两种 header 变体只剩最后一个；回到 `zip_groups` 时两条 URL 都套用同一 header，无 header 的那条 ID 不匹配。
- 修复：按 URL 保存有序的 header 变体列表；`zip_groups` 逐个变体计算 `stable_result_id`，选与 `hls.txt` ID 匹配的变体（无匹配再回退空 header 并告警跳过）。补充回归测试 `restores_ids_for_duplicate_urls_with_different_headers`。
- 验证：`cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test`（91 passed）通过；重建镜像并重启 28001 后 `candidates=212`、无 `skipping candidate` 告警，`东方卫视` 两条候选均在。

## 5. 发现的问题与差异（未在本次改动）

1. **update 耗时 26m37s（旧 ~14min）**：见 §2.1；原因为 `speed_test_limit=0` 时 Rust 默认并发 10，旧 Python 自动取 16。**后续已处理**：`speed_test_limit=0`/auto 默认并发已提高到 16（`--concurrency` 仍可覆盖），按 16 并发估算完整 update 约 16–17 分钟（未再跑全量，基于并发/超时数量折算）。
2. **`/ipv4`、`/ipv6`、`/hls/ipv4*`、`/hls/ipv6*` 兼容路由缺失**：原均返回 404。**后续已处理**：已补齐 12 条路由（`/ipv4`、`/ipv6`、`/ipv4/m3u`、`/ipv4/txt`、`/ipv6/m3u`、`/ipv6/txt`、`/hls/ipv4`、`/hls/ipv6`、`/hls/ipv4/m3u`、`/hls/ipv4/txt`、`/hls/ipv6/m3u`、`/hls/ipv6/txt`），从 `--output-dir/ipv4|ipv6/` 读取，content-type 与 PUBLIC_URL 重写同顶层；文件不存在返回 404（所以无有效 IPv6 源时 `/ipv6*` 仍为 404）。
3. **`ipv6/` 目录未产出**：Rust 按 URL 字面量严格分类，285 个 IPv6 字面量候选全部 timeout/unreachable（运营商内网 IPv6），故 0 有效、不写目录；旧 Python 的 `ipv6/` 88 条多为域名/IPv4 分类产物。IPv6 不可用是环境事实，但输出语义与旧版不同。
4. **QSV 警告**：每个生产者出现 `incompatible video parameters (5)`，但 5 路并发 + 单分片/30s 解码均 0 错误；湖南卫视出现 1 次输入 AAC decoder 告警 + 1 次 null muxer DTS 单调性警告。建议在 28000 切换前用真实 TV 长时观察 QSV 兼容性。
5. **5 个新频道无本地台标**（世界地理、女性时尚、宁夏卫视、电视指南、高尔夫网球）：`result.m3u` 回退到 `logo_url=http://home.lan:28000/logo/…`；切到 28000 后 URL 同域无影响，但对应 `/logo/<name>.png` 在 28001/28000 仍会 404，建议补 PNG。
6. **共享 legacy ID**：凤凰中文/凤凰卫视共用 3 个 URL → 3 个共享 `/hls/<id>.m3u8`，只路由到先出现的频道（凤凰中文）。这是 M2 legacy ID 的既有约束，未改。
7. **`deploy/compose.28001.yml` 仍是 M5-lite**：原引用 `iptv-rs:m2` 和只读生产 output。**后续已处理**：`deploy/compose.28001.yml` 已更新为 `iptv-rs:m5` + 独立可写 output/runtime + env；新增 `deploy/compose.28000.yml` 生产切换样例与 `deploy/README.md` 切换/回滚步骤（仅文件，不上线）。
8. **`update_startup=True`（生产配置）**：直接在 28001/28000 用 `--config-dir` 启动而 `IPTV_RS_UPDATE_STARTUP` 不覆盖，会在启动时触发约 26 分钟全量更新；切换方案需明确是否保留该行为。

## 6. 是否具备替换 28000 的条件

**判断：备选实例已具备进入 28000 切换评审的条件，暂不建议直接切换生产。** 理由：

- 已通过：full update 产出完整（result/m3u/hls/ipv4/EPG/日志/run_state）；28001 `serve` 端点与 content-type 正常；QSV 转码、hold-back=6s、3 个频道起播、30s 解码 0 error、5 路并发与 API 无阻塞、idle 60s 回收均验证通过；EPG 65 频道 + 4335 节目，台标/EPG icon 正常；旧 28000 全程未受影响。
- 切换前建议完成：① 决定 `update_startup` 策略（切换前预跑 update 时可用 `IPTV_RS_UPDATE_STARTUP=false`）；② ~~补 `/ipv4`、`/ipv6` 路由~~（后续已补）；③ ~~更新 compose~~（后续已更新并新增 `compose.28000.yml` 样例）；④ 在 28001 用真实 TV 并行观察 1 个晚高峰（19:00–22:00），重点看 QSV 告警/切源/首播与 28000 产出的差异；⑤ 由 owner 批准后再改 28000（本轮未触碰）。

## 7. 容器、停止与回滚

| 项 | 值 |
|---|---|
| 运行中容器 | `iptv-rs-m5`（`4db85a63e9dc`），镜像 `iptv-rs:m5`（`6881704f73a0`），`0.0.0.0:28001->28001`，`restart=no` |
| 输出目录 | `/vol2/1000/docker/iptv-rs/output`（可写） |
| Runtime | `/vol2/1000/docker/iptv-rs/runtime`（容器内 `/runtime`） |
| 源码 | `/vol2/1000/docker/iptv-rs-src`（备份 `/vol2/1000/docker/iptv-rs-src.bak-m2`） |
| 停止命令 | `sudo docker stop iptv-rs-m5 && sudo docker rm iptv-rs-m5` |
| 回滚 28001（可选） | 旧镜像 `iptv-rs:m2` 仍在；需要时可用 M5-lite 命令重建 `iptv-rs-m2` 容器（旧容器的运行 runtime 已清理） |
| 28000 生产 | `iptv-api` 全程未动，无需回滚 |

清理验证临时数据（可选，不影响 28000）：`sudo rm -rf /vol2/1000/docker/iptv-rs/output /vol2/1000/docker/iptv-rs/runtime`。
