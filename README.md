# iptv-rs

用单个 Rust 二进制替换 `iptv-api + nginx-rtmp + patch` 的中转核心。目标是让现有电视端 URL 不变，同时在服务端完成同频道多源候选、健康评分、自动切源、ffmpeg MPEG-TS 分片与 hold-back 缓冲。

- 当前状态：**M6（M4 功能 + M5 部署 + QSV 硬件解码/按频道 copy-normalize 优化）**
- 架构设计：[`DESIGN.md`](DESIGN.md)
- iptv-api 3.1.0 功能清点：[`docs/feature-matrix.md`](docs/feature-matrix.md)
- M6 GPU 实测记录：[`docs/m6-gpu-validation.md`](docs/m6-gpu-validation.md)
- M4 已实现只读 loopback 运维 API；可选 HTML 状态页未实现（见文末）

## 环境

- Rust（`rust-version = 1.85`；本地已用当前 stable 工具链验证）
- `/usr/local/bin/ffmpeg` 与 `/usr/local/bin/ffprobe`（本地 9.1、NAS 8.1.4 已验证；其他近期版本可用）
- macOS / Linux。Linux 上启动时会分别 smoke test QSV 编码和 QSV 解码；失败自动回退“CPU 解码 + QSV 编码”或 `libx264`

## 构建和测试

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo build --release
```

`cargo test` 包含：

- `stable_result_id` 生产向量、header 大小写/空白/Unicode 规范化
- playlist writer：startup 4 片、hold-back 发布边缘、窗口滑动、`MEDIA-SEQUENCE`、`DISCONTINUITY-SEQUENCE`、`EXTINF`、`TARGETDURATION`
- 健康评分、硬失败、软失败、warmup、切换冷却/上限、失败退避
- alias / `format_name` 规范化（繁简、空格、括号、HD、plus→+、通配符与 `re:` 别名）
- M3U/TXT 订阅、模板、local、白名单精确/关键字优先级、黑名单子串语义
- 测速过滤：`resolution_speed_map`、上下分辨率、`sort_by=speed,delay`、白名单置前、`output_urls_limit`、IPv4/IPv6 分桶
- 输出 golden：`result.txt` / `result.m3u` / `hls.txt` / `hls.m3u`、`tvg-id=别名主名`、logo、`x-tvg-url`、`/hls/<stable_id>.m3u8`
- 本地端到端更新：axum 假订阅源 + 假 master/media HLS + 假 TS 分片，覆盖 full/quick/manual、inline header 传播、stable id 重载、unmatch 与日志；另验证 `/hls` 请求发现更新 marker 后自动重载 catalog
- M2 中转端到端：ffmpeg lavfi 生成源分片 + axum 假 HLS 源，覆盖起播、hold-back、Range 206、同频道多 ID、短停顿不切源、长停顿切源及 `#EXT-X-DISCONTINUITY`、切后分片独立解码、idle 杀进程/重起、copy 与 libx264 转码、3 并发流下管理接口不阻塞以及超限 409
- M4 EPG：gzip/plain XML fixture、流式解析、别名主名匹配、时间窗与去重、64 MiB/256 MiB/500k 超限拒绝、确定性 gzip、重试与非阻塞失败、EPG `<icon>` 与本地 logo 对齐
- M4 HTTP：`/logo` 200/404/路径穿越拒绝、`/m3u`/`/hls/m3u` 本地 logo 覆盖与 legacy 开关、`/log/*` 200/404/202/503/409、loopback 健康/运行时/EPG/更新 API
- M4 调度：interval 从上轮结束计时、time 型按 `time_zone` 取最近每日时刻并跨天计算、startup 注入测试、短间隔 sleep、启动触发、SIGTERM 优雅停止和进行中更新取消

## 快速运行

```bash
cargo run --release -- serve \
  --output-dir /path/to/output \
  --listen 0.0.0.0:28001 \
  --public-url http://home.lan:28001 \
  --config-dir /path/to/config
```

默认参数（Gate A `hls_profile=tv_fast`）：`segment_seconds=2`、`holdback_seconds=4`、`startup_min_segments=2`、`startup_holdback_seconds=0`（首个 playlist 至少 2 个已校验分片可见后发布，进入 Playing 后升为 2 个目标分片的稳态 hold-back）、`playlist_window_seconds=60`、`idle_seconds=60`、`max_streams=20`、`segment_retention_seconds=30`、`failed_session_retention_seconds=60`。需要回到 Gate A 之前的默认行为（3s/6s、4 片启动、无同源快重试、30s 阻塞等待、segment `no-cache`、容量 409）时设置 `hls_profile = "compat"`（TOML/INI/env）。`--listen` 默认 `0.0.0.0:28001`；生产接管时由 Compose/反向代理映射到 `28000` 即可。

`serve` 提供 `--config-dir` 时按配置运行 M4 调度器：`open_update=False` 时不调度；`update_startup=True` 启动后立即触发一次；`update_mode=interval|time`、`update_interval`（小时，按上轮结束后计时）、`update_times`（每日 `HH:MM`）和 `time_zone` 控制后续触发。没有 `--config-dir` 时不会自动更新。原有 `--update-on-start` 仍保留为“监听前强制跑一轮 full”的显式开关：

```bash
cargo run --release -- serve \
  --config-dir /path/to/config \
  --output-dir /path/to/output \
  --update-on-start
```

### Gate A：generation 回滚 / 镜像修复 / secret 与歧义策略

```bash
# 强制回滚到指定 committed generation（校验 hash/schema、展开并原子替换顶层镜像、写 catalog.reload、切 current.json）
cargo run --release -- rollback --output-dir /path/to/output --run-id <run_id> \
  [--runtime-dir /run/secrets/iptv-rs]

# 从 current.json 指向的 generation 重新生成/校验顶层兼容镜像（旧二进制读取的文件被破坏时使用）
cargo run --release -- repair-mirrors --output-dir /path/to/output \
  [--runtime-dir /run/secrets/iptv-rs]

# 指定只读 secret store 与歧义 legacy URL 策略
cargo run --release -- serve --output-dir /path/to/output \
  --secret-store /run/secrets/iptv-rs/candidate-secrets.v1.json \
  --ambiguous-legacy-policy first   # 或 reject
```

- `serve` 读取 `output/current.json` 指向的 generation 作为权威：`/m3u`、`/hls`、`/txt`、`/content`、`/hls/m3u`、`/data/*`、`/ipv4*`、`/ipv6*` 与 `/api/generation`、`/api/candidates` 都来自 generation/当前 Catalog；只有不存在 `current.json` 的旧部署才回退读顶层镜像。顶层 `result.*`/`hls.*` 仍由 update 写为旧二进制兼容镜像。每次兼容读取都会按 generation manifest 校验所读文件 checksum：发现损坏时丢弃缓存并回退上一个 committed generation，无可用回退时返回 503 失败关闭（不输出损坏内容）；`/api/generation`、`/api/candidates`、`/api/runtime` 会检测 generation pointer/标记变化并在响应前刷新 Catalog，外部 update 后无需等待 `/hls` 请求。EPG（`output/epg/epg.xml`、`epg.gz`、`status.json`）由 EPG 流水线独立生成，不进入不可变 generation；`/epg/epg.xml` 与 `/epg/epg.gz` 都读取当前 output EPG（generation 若镜像了 `epg/*` 则优先）。
- `ambiguous_legacy_policy=first`（默认）延续首个映射，并在日志、`/api/runtime`、`/api/candidates` 与 `/hls/<legacy>.m3u8` 响应头（`X-Iptv-Ambiguous`、`X-Iptv-Canonical-Channel-Id`）标出歧义；`reject` 对歧义 legacy URL 返回 **410 Gone**（`error_code=ambiguous_legacy_id`，带 canonical 迁移路径列表），不会误播或返回无关 404。
- 秘密边界：原始上游 URL 与 headers 只保存在受限 secret store（`candidate-secrets.v1.json`，0600，建议只读挂载给 serve），不进入 generation、`candidate-pool.v1.json`、`candidate-metadata.json`、identity registry、日志、`/api/runtime`、`/api/candidates`、错误消息或 `recent_switches`。`ActiveSourceSnapshot` 只暴露 `url_display`（去 userinfo/query/fragment）与 `url_hash`（`sha256:`），兼容字段 `url` 也始终是脱敏展示值。顶层 legacy `result.txt`/`result.m3u` 作为 IPTV 产品输出由 update 在镜像阶段从 generation 占位符展开，可含必要的原始 URL；新服务的 `/m3u` 等路由从 generation 读取并在内存中展开占位符，不把顶层镜像当权威。已有 secret store 不可读/损坏时 update fail-closed（保留原 store、旧 pointer 与旧 generation），不会用空 store 覆盖导致旧 generation 无法 rollback。
- 候选元数据：`CandidateRecord`/`SourceMetadata` 可选携带 `video_profile`、`video_level`、`pix_fmt`、`bit_depth`、`b_frames`、`gop_frames`、`video_bitrate_kbps`、`audio_bitrate_kbps`、`audio_sample_rate`、`audio_channels`（update 在 ffprobe/HLS `CODECS`/`BANDWIDTH` 可得时填充）；缺失时 `auto` 保守走 normalize，运行时首片 TS 校验仍是最终权威。

## 部署（28001 并行验证 / 28000 生产）

- **28000 生产使用 Gate A 独立镜像 tag `iptv-rs:gate-a-prod`**：`deploy/compose.28000.yml`（`iptv-rs` / `iptv-rs-update`）已按 Gate A 对齐——serve 只读挂载受限 secret store，`IPTV_RS_OPEN_UPDATE=false`、`IPTV_RS_UPDATE_STARTUP=false`，更新由 `iptv-rs-update` one-shot 或宿主机 cron 执行。**绝不重建或覆盖 `iptv-rs:m8`**（m8 保留用于回滚）。当前 28000 仍为 m8 回滚态（14:57 备份 output；Gate A 新 generation 保存在 `rollback-20270102-main-broken`），切换/回滚由 owner 批准后按 `deploy/README.md` §6 手工执行。
- **28001 验证使用独立镜像 tag `iptv-rs:gate-a`**：`deploy/compose.28001.yml` 的 serve（`iptv-rs-m5`）与 update one-shot（`iptv-rs-m5-update`）都使用 `iptv-rs:gate-a`，不会覆盖 28000 生产 tag 或保留的回滚 tag `iptv-rs:m8`。
- **update 环境变量**：`deploy/compose.28000.yml` / `deploy/compose.28001.yml` 的 update one-shot service 与文档中的定时 update 命令都带 `IPTV_RS_LOGO_LEGACY_EXTERNAL=true`（`tvg-logo` 在 update 渲染 generation 时决定，漏掉会回到本地 http logo）。update、`rollback` 与 `repair-mirrors` 共用 `output/.update.lock` 严格串行化；`output/generations/.commit.lock` 只保护短 commit/镜像事务。
- **网络**：`deploy/compose.28001.yml` 的两个 service 都加入外部 **`iptv-v6`** 网络（顶层 `networks.iptv-v6.external: true`），避免落到 `enableIPv6=false` 的默认网络；部署前确认 `docker network inspect iptv-v6` 存在。
- **NAS 28001 目录布局**：
  - `/vol2/1000/docker/iptv-rs/output` → `/output`：`current.json`、`generations/<run_id>/` 与顶层兼容镜像（旧消费者使用）。
  - `/vol2/1000/docker/iptv-rs/runtime` → `/runtime`：HLS 临时分片与序列状态（**不放密钥**）。
  - `/vol2/1000/docker/iptv-rs/secrets` → `/run/secrets/iptv-rs`：受限 `candidate-secrets.v1.json`（0600）；serve 只读 `:ro`，update one-shot 可写。
- **update one-shot 预跑**（先写 generation + `candidate-secrets.v1.json`，再启动 serve；update service 已带 `IPTV_RS_LOGO_LEGACY_EXTERNAL=true`）：
  ```bash
  # 28001 验证：预跑一次 update（写入 output/generations 与 secrets/candidate-secrets.v1.json）
  sudo docker compose -f deploy/compose.28001.yml run --rm iptv-rs-m5-update
  # 启动 28001 验证实例（serve 只读挂载 secrets）
  sudo docker compose -f deploy/compose.28001.yml up -d
  # 28000 生产（owner 批准切换后；镜像 iptv-rs:gate-a-prod，保留 m8 回滚现场）
  sudo docker compose -f deploy/compose.28000.yml run --rm iptv-rs-update
  sudo docker compose -f deploy/compose.28000.yml up -d
  ```
- 完整构建（`iptv-rs:gate-a` / `iptv-rs:gate-a-prod`，不覆盖 `iptv-rs:m8`）、验证、定时 update（cron/systemd，环境含 `IPTV_RS_LOGO_LEGACY_EXTERNAL=true`）、`rollback` / `repair-mirrors` 与 28000 切换/回滚步骤见 `deploy/README.md`。QSV/首播临时止血配置键（`IPTV_RS_QSV_HW_DECODE=false`、`IPTV_RS_HLS_PROFILE=compat`、`IPTV_RS_PLAYLIST_WAIT_SECONDS=30`）见 `deploy/README.md` §7。

## M3 更新流水线

```bash
cargo run --release -- update \
  --config-dir /path/to/config \
  --output-dir /path/to/output \
  [--mode full|quick|manual] \
  [--concurrency N] \
  [--channels 'CCTV-*'] \
  [--dry-run]
```

- `--mode` 覆盖 `speed_test_mode`：`full` 测全部普通候选；`quick` 每频道达到 `speed_test_target`（默认 `output_urls_limit`）后停止；`manual` 只抓取/聚合，不发测速请求。未显式给 `--mode` 时读取配置；`open_speed_test=False` 且无 `speed_test_mode` 时按 `manual`。
- `--concurrency` 同时控制订阅抓取和测速并发；默认取 `speed_test_limit`（>0），否则 16（`speed_test_limit=0`/auto 时等价于旧版 `performance_mode=fast` 的并发）。
- `--channels` 是模板频道/主名/`分类/频道名` 的 glob（支持 `*`、`?`、逗号多模式）。
- `--dry-run` 会跑完整流水线但在任何输出目录写入之前停止（不写结果、日志、run_state 或 reload marker）；仍会访问配置里的订阅源，测试时请使用本地 mock 或关闭订阅。

每轮流程：

1. 读取 `config.ini` + `user_config.ini`（`[Settings]` 覆盖）、`alias.txt`、模板 `source_file`（自动优先 `user_demo.txt`）、`user_subscribe.txt`/`subscribe.txt`、白名单、黑名单和 `local.txt`。
2. 并发抓取订阅（M3U/TXT，支持每源 UA/Referer/Origin 和 `[WHITELIST]`），按 alias 主名 + `format_name` 规范化匹配模板，未匹配写入 `log/unmatch.*`。
3. 若 `open_epg=True`，抓取 `epg.txt`（可选 `open_subscribe_epg` 发现 M3U 的 `x-tvg-url`/`url-tvg`），对压缩 64 MiB、解压 256 MiB、500k programme 限额；失败重试但绝不阻塞主更新。XML 用 `quick-xml` 流式解析，按 alias 主名对齐 M3U `tvg-id`，保留 `[now-1d, now+14d]`，按来源优先级（白名单 > 配置 > 发现）以频道/start/stop 去重，写 `output/epg/epg.xml`、`epg.gz`（mtime=0）和 `epg/status.json`。
4. 聚合并按 `stable_result_id(url, headers)` 去重：模板 local、`local.txt`（`$!` 标记白名单）、白名单精确/全局/关键字、订阅源；普通候选应用大小写敏感的黑名单 URL 子串过滤，白名单/HLS 特殊候选绕过并排前。
5. 测速：HEAD + GET，超时与重定向限制；HLS master 选最高 `BANDWIDTH`，广告/无信号/短 `ENDLIST` 过滤，取 `[-3:-1]` 末尾前两个完整分片，单请求 4 MiB / 2s；缺少分辨率且速度通过最低阈值时调用 `ffprobe` 获取分辨率/fps/codec。
6. 过滤/排序：`open_filter_speed` + `min_speed` / `resolution_speed_map`，`open_filter_resolution` + `min_resolution` / `max_resolution`，`sort_by`（speed 降、delay 升、resolution 降）；白名单/HLS 置前不测速；按 `origin_type_prefer` 与 IPv4/IPv6 桶排序，最后 `output_urls_limit` 截断。
7. 原子写输出并更新 `data/catalog.reload`。正在运行的 `serve` 在下一次 `/hls/...` 请求发现 marker 内容变化后重新装载 `result.txt` + `hls.txt`（通过 `result.m3u` 还原 header，继续校验 `stable_result_id`）；也可由 loopback 调用 `POST /api/reload`。

输出文件（均在 `--output-dir`）：

```text
current.json                       # 原子 pointer（供新服务读取）
generations/<run_id>/              # 不可变 generation：manifest.v1.json + 文件校验和 + mirror 清单
  result.txt, result.m3u           # generation 内为 {{secret:...}} 占位符
  hls.txt, hls.m3u
  data/candidate-pool.v1.json      # 全量候选池（无原始 URL/headers）
  data/candidate-metadata.json     # 候选 codec/resolution/fps 等元数据
result.txt, result.m3u             # 顶层兼容镜像（旧消费者/IP-TV 产品输出，展开后的原始 URL）
hls.txt, hls.m3u                    # open_rtmp=True 时生成
ipv4/{result,hls}.{txt,m3u}        # 有 IPv4 结果时
ipv6/{result,hls}.{txt,m3u}        # 有 IPv6 结果时
log/result.log, log/result.jsonl
log/speed_test.jsonl, log/speed_test.log
log/statistic.jsonl, log/statistic.log
log/unmatch.jsonl, log/unmatch.log
log/runtime.jsonl, log/log.log
log/subscribe/<sanitized-source-url>.txt
epg/epg.xml, epg/epg.gz, epg/status.json  # open_epg=True 时
data/run_state.json
data/catalog.reload
```

`hls.txt` / `hls.m3u` 使用 `stable_result_id(url, headers)` 生成 `<public_url>/hls/<id>.m3u8`。`public_url` 优先级：环境变量 `PUBLIC_URL` > `config.ini`/`user_config.ini` 的 `public_url` > 默认 `http://home.lan:28000`。`result.m3u`/`hls.m3u` 的 `tvg-id` 使用 alias 主名，`tvg-name` 使用 `format_name` 规范化名，`tvg-logo` 默认先查 `logo_dir/<主名>.<logo_type>`（再查 png/jpg/svg 等扩展），命中时写 `<public_url>/logo/<文件名>`；未命中回退 `logo_url/<主名>.<logo_type>`（`open_subscribe_logo=True` 时可回退订阅 logo）。设置 `logo_legacy_external=True` 可跳过本地存在性检查，保留 M3 的外网/配置 logo 行为。`x-tvg-url` 在 `open_epg=True` 时写入。

验证配置（不写任何生产文件）：

```bash
cargo run --release -- check-config \
  --output-dir /path/to/output \
  --config-dir /path/to/config

# 额外抓取并解析每个候选 HLS playlist，打印类型和分片数
cargo run --release -- check-config \
  --output-dir /path/to/output \
  --config-dir /path/to/config \
  --probe --json
```

校验 ID 向量或导出候选 ID：

```bash
cargo run --release -- dump-ids \
  --url 'http://122.136.195.178:8085/hls/1/index.m3u8'
# 2db641b54bb7f1bef9abc43f

cargo run --release -- dump-ids --output-dir /path/to/output
# <channel_key>\t<stable_result_id>\t<url>
```

`--version` 由 clap 提供：`cargo run --release -- --version`。

## 候选来源

`serve` 启动时按以下顺序装载：

1. `--candidates <json>`：测试/手工配置优先（旧 candidates_file 兼容）。
2. 否则若存在 `--output-dir/current.json`，读取其指向且通过 manifest/文件校验和的不可变 generation（`data/candidate-pool.v1.json`），从受限 secret store 按 `secret_ref` 在内存解析原始 URL/headers；当前 generation 校验失败时自动回退到上一个 committed generation。secret 缺失的候选标记 `secret_missing` 且不可用，不会回退到明文。
3. 否则（无 pointer 的旧部署/测试夹具）读取 `--output-dir/result.txt` 和 `--output-dir/hls.txt`：
   - `result.txt` 支持 `分类,#genre#` 段、`频道,URL` 行；
   - `hls.txt` 为 `频道,http://.../hls/<id>.m3u8`；
   - 按频道、按出现顺序 zip URL 与 HLS id；
   - 若存在 `result.m3u`，从中恢复每个 URL 的 `#EXTVLCOPT:http-*` header 后重新计算 `stable_result_id(url, headers)`；不匹配的候选跳过并写 `warn` 日志。

`--candidates` 支持三种 JSON 形状：

```json
[
  {
    "channel": "CCTV-1",
    "category": "央视",
    "sources": [
      {"url": "http://example.com/live.m3u8"},
      {
        "url": "http://backup.example.com/live.m3u8",
        "headers": {"User-Agent": "okhttp/4.12"}
      }
    ]
  }
]
```

也可以使用 `{"channels": [...]}`、单频道对象、`{"CCTV-1": ["http://...", {"url": "http://...", "headers": {...}}]}`，或最简的 `{"CCTV-1": "http://..."}` / `[{"channel": "CCTV-1", "url": "http://..."}]`。候选的 `id` 可省略（自动计算）；如果显式提供但和 `stable_result_id` 不一致，会被跳过并记录警告。

## HTTP 路由

| 路由 | 说明 |
|---|---|
| `GET /hls/<legacy_id>.m3u8` | 兼容入口。**同一频道的所有候选 id 都映射到同一个频道 actor**，返回服务自己生成的 hold-back playlist |
| `GET /hls/<legacy_id>.ts` | 兼容 TS 入口，返回该频道最近已发布分片，支持 Range |
| `GET /hls/<channel_key>-<seq>.ts` | playlist 内使用的稳定分片 URI，支持 200/206/416、`Accept-Ranges: bytes`、`Cache-Control: no-cache` |
| `GET /hls/<channel_key>/<seq>.ts` | 备用嵌套分片路径 |
| `GET /m3u` | 读取 `current.json` 指向 generation 的 `result.m3u` 并在内存展开 secret 占位符；无 pointer 时回退 `output-dir/result.m3u` |
| `GET /hls/m3u` | 读取 generation 的 `hls.m3u`（无 pointer 时回退顶层镜像） |
| `GET /txt` | 读取 generation 的 `result.txt`（同上） |
| `GET /hls` | 优先 generation 的 `hls.m3u`，否则 `hls.txt` |
| `GET /hls/txt` | 读取 generation 的 `hls.txt` |
| `GET /content` | 兼容内联结果（从 generation 读取） |
| `GET /data/candidate-pool.v1.json`、`GET /data/candidate-metadata.json` | 从 committed generation 读取公开候选池/元数据（无原始 URL/headers）；无 pointer 时回退顶层镜像 |
| `GET /logo/<filename>` | 从 `logo_dir`（默认 `config/logo`）读取 `png/jpg/jpeg/svg/webp/gif`；缺失 404，清洗后非法/路径穿越/符号链接越界 400 |
| `GET /epg/epg.xml`、`GET /epg/epg.gz` | 返回 EPG 输出（gz 不二次编码）；EPG 由 EPG 流水线写在 `output-dir/epg/`（不在 generation 快照内），两个端点都读取当前 output EPG（若 generation 镜像了 `epg/*` 则优先读校验后的 generation 副本） |
| `GET /log/result`、`/log/speed-test`、`/log/statistic`、`/log/unmatch` | 默认 `text/plain`；`?format=json` / `jsonl` / `ndjson` 返回 `application/x-ndjson`；有内容 200，否则按 `run_state` 返回 404/202/503/409 |
| `GET /stat` | 返回空 `<rtmp/>` XML |
| `POST /on_done` | 兼容空 200 |
| `GET /api/health` | **仅 loopback**，返回服务健康、更新/EPG/调度摘要和流容量 |
| `GET /api/runtime`、`GET /api/rtmp/runtime` | **仅 loopback**，返回 active/starting、每频道 active source、健康分、切换次数、buffer occupancy、idle 剩余、producer pid、调度状态和最近 50 条切源事件（原因/源/耗时/切换前后健康分） |
| `GET /api/epg/status` | **仅 loopback**，返回最近 EPG 抓取状态（从未运行返回 `never_run`） |
| `GET /api/update/status` | **仅 loopback**，返回 `run_state.json` + 调度器最近/下次运行状态 |
| `GET /api/runtime/identity` | 仅 loopback 的进程/版本信息 |
| `GET /api/generation` | **仅 loopback**，返回 `current.json` 指向并校验通过的 generation 元数据（run_id/sequence/checksum/fallback/secret 摘要），无 pointer 时 `mode=legacy_mirror` |
| `GET /api/candidates` | **仅 loopback**，返回脱敏候选池（`url_display`/`url_hash`/`secret_ref`/指纹/metadata）、canonical channel_id 与 `ambiguous_legacy_ids`；不返回原始 URL/headers |
| `POST /api/reload` | **仅 loopback**，立即重新装载 Catalog（generation 或旧 result/hls） |
| `GET /hls/<channel_id>.m3u8` | canonical 固定入口；`/hls/<legacy_id>.m3u8`、`/hls/<legacy_channel_key>.m3u8` 为只读 alias |
| 歧义 legacy id | `first`（默认）：路由到首个映射并标头/日志/API；`reject`：**410 Gone** + 迁移提示，不误播 |
| 其它 | 404 JSON |

静态文件响应时，会把文件内的 `http://home.lan:28000` 重写为 `--public-url`/`PUBLIC_URL`（用于 28001 并行验证）。CORS 允许任意来源，并通过 `Access-Control-Expose-Headers` 暴露 `Retry-After`、`Content-Length`、`Content-Range`、`Accept-Ranges`、`Content-Type` 与 `X-Iptv-Ambiguous`/`X-Iptv-Canonical-Channel-Id`，供 H5 验证页等跨源客户端读取 503 重试提示与歧义标记。

## 频道 actor 与中转行为

- 每频道一个 actor mailbox；HTTP handler 不直接启动/杀死 ffmpeg。actor 复用、序列状态文件（`<runtime>/state/channels/<actor_id>.json`）和分片 URI 前缀使用不可变 actor 身份：有 canonical `channel_id` 时用它，否则用旧 channel key；换分类/改名只原地热更新同一 actor，序列不重置、旧候选在 session 内继续可达。
- 状态：`Idle → Starting → Buffering → Playing → Switching → Stopping`，失败且无可用源时为 `FailedIdle`。
- 每 active 源一个 ffmpeg 子进程，使用独立 attempt 目录与 `segment` muxer 输出目标分片；通过 ffmpeg 的 live m3u8 manifest 发现**已关闭的完整分片**。输入带 `-rw_timeout`/`-probesize`/`-analyzeduration`，首片超时由 actor watchdog 兜底。
- 分片必须先通过轻量 MPEG-TS 校验（188 字节对齐、sync、连续计数器、PAT/PMT、首个 H.264 帧为 IDR、SPS/PPS 在首个 IDR 前、PTS 连续且分片时长在范围内、音频为 AAC-LC），首片/切源首片再做 ffprobe + 全解码 smoke 深检；之后才以原子 rename 移入 `<runtime>/hls/<channel_key>/segments/`（文件名从 0 递增）。校验失败的 TS 不会进入 playlist。
- 输出指纹在 session 级固定：
  - `normalize` 默认 1280x720 / 25fps / H.264 Main@3.1 / yuv420p / 无 B 帧 / `b:v=3200k maxrate=4000k bufsize=8000k`，AAC-LC 48kHz/2ch/128k；显式 `normalize_height=1080` 覆盖为 1920x1080 / Main@4.0 / 5000k/6000k/12000k，`normalize_fps` 支持 `25`、`30000/1001` 或 `auto`。
  - `copy`：`-c:v copy -bsf:v dump_extra`，音频统一重编码为 AAC-LC 48kHz/2ch/128k；视频仅允许 H.264 8-bit 4:2:0，缺少/非 AAC-LC 音频的 video-only TS 一律拒绝发布。`auto` 先按 metadata 预筛，且只消费新鲜持久化的实际指纹缓存（`<runtime>/state/copy-verify/<actor_id>.json`，TTL 300s）：缓存中已有至少 `copy_min_verified_candidates=2` 个同指纹候选时才直接进入 copy；缓存缺失、过期或不足时本次 session 立即 normalize，绝不等待首片探测，后台以 2–5s 有界预算并发验证候选首片并写缓存供后续 session 使用。显式 `transcode_mode=copy` 是 operator override，不受缓存门槛限制；单候选时 `copy_no_failover_override=true`（快照同时暴露 `copy_verified_candidates` 计数）。
  - 一次可见 session 内绝不混用 copy/normalize；首次对外发布前 copy 校验失败可回退 normalize，发布后 copy 候选指纹不一致只会切同指纹候选，全部失效即结束 session 等 idle 重开。
  - 去掉每分片 `-reset_timestamps 1`：同一 producer 内 PTS 连续；切换、QSV→CPU 重建、idle/FailedIdle 恢复的首片写恰好一次 `#EXT-X-DISCONTINUITY`。QSV→CPU 只允许逻辑输出指纹一致并重新校验，实际不一致直接结束 session。
- 回退：QSV 编码 smoke 失败用 `libx264`；QSV 硬解失败时 CPU 解码 + QSV 编码，仍失败再回退 libx264（保持同一逻辑指纹并重新校验）。
- ffmpeg stderr 不再丢到 `/dev/null`，每条写入 tracing 日志（`iptv_rs::ffmpeg`），URL/header 先脱敏；stderr 只用于本地 pipeline/TS/codec 诊断，从不在 stderr 中猜 HTTP 状态码，HTTP 分类由独立 reqwest probe 完成。
- 每个 producer 使用进程组启动；停止时先 `SIGTERM`，2s 后 `SIGKILL` 进程组，避免 shell/子进程泄漏。

### 健康评分、错误分类与恢复

- 指标：分片墙钟间隔、media delivery、吞吐 goodput、stall/overdue、jitter、error rate（α=0.2 EWMA + 15s 窗口），健康分权重 `delivery 40% + goodput 20% + stall 20% + jitter 10% + error 10%`。
- 结构化 `ErrorClass`（`src/hls/error.rs`）区分 HTTP 状态、连接/读超时、DNS、TLS、连接重置、半片、非法 playlist/TS、不支持 codec、本地 pipeline/spawn 等，并映射动作矩阵：本地 pipeline/spawn 只做同源回退且**不计入源健康/退避**；临时网络/429/5xx 同源快重试（500ms/1s/2s ±20% jitter，总预算 `source_recovery_deadline_seconds=12`）；永久 HTTP/TLS 立即切源；HLS/TS/codec 先本地回退或 probe 再切源。
- 首片 `first_segment_timeout_seconds=8` 为硬失败：直接切下一个候选，不在启动期重复等 3 次；启动期单候选失败直接换下一候选，无候选进入 `FailedIdle`。
- 正常冷启动不先等 probe：启动 producer 后最多等 `min(2s, first_segment_timeout/3)`，仍无进度/出错才在剩余恢复预算内发起一次独立 HTTP/HLS 分类 probe。
- 频道级共享 reconnect grace：`max(reconnect_grace_min_seconds=10, 2*目标分片时长 + reconnect_grace_startup_budget_seconds=8)`，硬上限 `reconnect_grace_max_seconds=20`（4s copy 分片至少 15s）。grace 内任何客户端（含新客户端）都拿到最后完整旧 playlist 200 且 `MEDIA-SEQUENCE` 不推进；grace 到或确认无可用源后统一 503 + `Retry-After: 2` + `Cache-Control: no-store`；新首片校验并发布后才恢复 200。状态是频道级，不按客户端区分。
- `FailedIdle` 后台恢复：`failed_idle_retry_initial_seconds=2` 指数增长到 `failed_idle_retry_max_seconds=300` + jitter；无访问超过 `idle_seconds` 后停止后台重试回到 Idle。源失败退避（5s/15s/60s…）与 FailedIdle 恢复使用统一上限体系；失败计数只在稳定 `stable_reset_seconds=60` 或连续有效分片后清零。
- 软切仍受 `switch_cooldown_seconds` 与 10 分钟 `max_auto_switches` 约束；Gate A 不做暖备/L1 或自动软切评分。

### hold-back playlist、序列持久化与 HTTP 语义

- 启动期 `startup_holdback_seconds=0`：至少 `startup_min_segments=2` 且至少 `startup_min_publishable_segments=2` 个已校验分片可见后才发布首个 playlist；进入 Playing 后 `holdback_seconds=4`（2 个目标分片）生效。
- 发布边缘同时受最新媒体时间与墙钟 age 约束；playlist 每次变化都先写 `<runtime>/hls/<channel_key>/playlist.m3u8.tmp` 再 rename+fsync，然后原子替换内存快照。
- 序列状态保存在独立持久化目录 `<runtime>/state/channels/<actor_id>.json`（或 `state_dir`），并写可靠备份 `<actor_id>.json.bak`，不在 `Registry::shutdown_all` 清理的 `<runtime>/hls` 下：每频道单写者 + `flock` 文件锁 + epoch；每次发布前先原子写入并 fsync backup 再写 primary，保存 `next_media_seq_reserved`（按 `sequence_reservation_block=128` 预留块）与 `discontinuity_sequence_high_water`（write-ahead），崩溃后丢弃未用预留、只前进不回退。primary 损坏/读取失败时优先恢复校验通过的 backup；无有效 backup 时使用 epoch 派生安全高水位，绝不回退到 0；只有没有任何状态或历史证据的真正首次启动才从 0 开始。状态写失败时停止发布新分片并保住旧 playlist/旧 TS，每 5s 重试持久化；启动时 sequence store 打开失败（例如临时锁冲突）不会永久丢分片，actor 会按 1s/2s/4s/…/30s 退避重新打开并恢复已持久化高水位。
- `MEDIA-SEQUENCE` 单调递增；切换、重建 producer 或新 session 首片前写 `#EXT-X-DISCONTINUITY`；旧 discontinuity 滑出窗口时递增 `EXT-X-DISCONTINUITY-SEQUENCE`；跨进程重启按已持久化高水位继续。
- 分片窗口淘汰后仍保留 `segment_retention_seconds=30`；失败/切换期间保留 `failed_session_retention_seconds=60`，避免 retention 边界 404；切换期间旧窗口继续可读。
- HTTP：playlist 返回 `application/vnd.apple.mpegurl; charset=utf-8`、`Cache-Control: no-cache, max-age=0, must-revalidate`、`Pragma: no-cache` 和显式 `Content-Length`；segment 返回 `video/mp2t`、`Cache-Control: public, max-age=60, immutable`、`Accept-Ranges: bytes`，支持 HEAD、Range/206/416；容量耗尽、无可用源或等待超时返回 503 + `Retry-After: 2` + `Cache-Control: no-store`。首次 playlist 请求最多等待 `playlist_wait_seconds=1.5`，超时返回 503 + `Retry-After`（后台 producer 继续启动，后续请求可拿到 200），不阻塞 30s。
- 脱敏：统一由 `src/secrets`（`display_url`/`url_hash`/`redact_json`/`redact_text`）提供单一真源；`/api/runtime`、`/api/candidates`、`recent_switches`、错误响应、日志、`check-config --probe`/`dump-ids` 输出中的 URL 一律去掉 userinfo/query/fragment，header 值不输出。`ActiveSourceSnapshot` 以 `url_display` + `url_hash`（`sha256:`）为准，兼容字段 `url` 也只承载脱敏展示值。原始候选 URL/headers 来自受限 secret store（`candidate-secrets.v1.json`，0600），只在内存中供 producer/actor 使用。
- 运行快照新增 `last_error_class`、`reconnect_attempt`、`next_retry_at`/`next_retry_in_seconds`、`startup_started_at`/`startup_ready_ms`/`ready_at`、`grace_remaining_ms`、`output_fingerprint`、`copy_no_failover_override`、`copy_verified_candidates`、`segments_published_total`/`segments_dropped_total`/`segments_rejected_total`、`producer_restarts_total`、`reconnect_total`、`failed_idle_total`、`recovered_total`、`sequence_persist_fail_total`、`sequence_regression_total` 与 HTTP 请求/503/Range/404 计数；原有字段保持兼容。

## 配置项

优先级（后者覆盖前者）：

1. 内置默认值
2. `--config-dir/iptv-rs.toml`（可选）
3. `--config-dir/config.ini` → `user_config.ini`（只读，`[Settings]` 缺失 fail-fast）
4. 环境变量
5. CLI 参数

旧 INI M2 映射：`rtmp_idle_timeout`、`rtmp_max_streams`、`rtmp_transcode_mode`、`public_url`。M4 调度/台标映射：`open_update`、`update_startup`、`update_mode`、`update_interval`、`update_times`、`time_zone`、`logo_dir`、`logo_type`、`logo_legacy_external`。

M3 `update` 额外读取的常见 key：

```text
source_file, local_file, output_urls_limit/urls_limit
open_local, open_subscribe, open_unmatch_category, open_empty_category
open_update_time, update_time_position, open_url_info, open_m3u_result
speed_test_mode, open_speed_test, speed_test_limit, speed_test_target, quick_test_target
speed_test_timeout, open_filter_speed, open_filter_resolution, open_filter_ad, open_supply
min_resolution, max_resolution, min_speed, resolution_speed_map, sort_by
ipv6_support, ipv_type, ipv_type_prefer, origin_type_prefer
open_epg, open_subscribe_epg, epg_file, epg_max_compressed_bytes, epg_max_decompressed_bytes
epg_max_programmes, epg_max_sources, epg_retry_attempts, epg_retry_delay_ms
logo_dir, logo_url, logo_type, open_subscribe_logo, logo_legacy_external
open_rtmp, open_headers, user_agent, request_timeout
open_update, update_startup, update_mode, update_interval, update_times, time_zone
```

M3/M4 额外环境变量：`PUBLIC_URL`、`IPTV_RS_UPDATE_MODE`、`IPTV_RS_UPDATE_CONCURRENCY`、`IPTV_RS_FFPROBE_PATH`、`IPTV_RS_OPEN_UPDATE`、`IPTV_RS_UPDATE_STARTUP`、`IPTV_RS_UPDATE_INTERVAL_HOURS`、`IPTV_RS_UPDATE_TIMES`、`IPTV_RS_TIME_ZONE`、`IPTV_RS_LOGO_DIR`、`IPTV_RS_LOGO_TYPE`、`IPTV_RS_LOGO_LEGACY_EXTERNAL`、`IPTV_RS_OPEN_SUBSCRIBE_EPG`、`IPTV_RS_EPG_MAX_COMPRESSED_BYTES`、`IPTV_RS_EPG_MAX_DECOMPRESSED_BYTES`、`IPTV_RS_EPG_MAX_PROGRAMMES`、`IPTV_RS_EPG_MAX_SOURCES`、`IPTV_RS_EPG_RETRY_ATTEMPTS`、`IPTV_RS_EPG_RETRY_DELAY_MS`。更新流水线读取 `config.ini`/`user_config.ini` 时同样要求存在 `[Settings]`（文件存在但 section 缺失会 fail-fast）。

`iptv-rs.toml` 示例：

```toml
[hls]
profile = "tv_fast"          # tv_fast (Gate A 默认) | compat (旧默认行为回退)
segment_seconds = 2.0
holdback_seconds = 4.0
startup_min_segments = 2
startup_min_publishable_segments = 2
startup_holdback_seconds = 0.0
playlist_window_seconds = 60.0
idle_seconds = 60.0
max_active_producers = 20
switch_cooldown_seconds = 30.0
max_auto_switches = 3
auto_switch_window_seconds = 600.0
segment_retention_seconds = 30.0
failed_session_retention_seconds = 60.0
transcode_mode = "auto"      # auto | copy | normalize
qsv_hw_decode = true         # Linux QSV 硬解开关；失败自动回退
# normalize 输出指纹（720p 默认；1080p 显式覆盖）：1280x720/25fps/Main@3.1/3200k/4000k/8000k
normalize_height = 720
normalize_fps = "25"         # 25 | 30000/1001 | auto
target_audio_codec = "aac_low"
target_audio_rate = 48000
target_audio_channels = 2
target_audio_bitrate_kbps = 128
copy_validate_first_segment = true
copy_max_segment_seconds = 6.0
copy_min_verified_candidates = 2
discontinuity_on_session_start = true
persist_sequence_state = true
sequence_reservation_block = 128
# state_dir = "/var/lib/iptv-rs/state"  # 默认 <runtime_dir>/state，独立于 runtime/hls
reconnect_grace_min_seconds = 10.0
reconnect_grace_max_seconds = 20.0
reconnect_grace_startup_budget_seconds = 8.0
source_recovery_deadline_seconds = 12.0
same_source_retries = 3
retry_backoff_initial_ms = 500
retry_backoff_multiplier = 2.0
retry_backoff_max_ms = 4000
retry_jitter_pct = 20.0
failed_idle_retry_initial_seconds = 2.0
failed_idle_retry_max_seconds = 300.0
failed_idle_retry_jitter_pct = 20.0
stable_reset_seconds = 60.0
playlist_wait_seconds = 1.5
playlist_cache_control = "no-cache, max-age=0, must-revalidate"
segment_cache_control = "public, max-age=60, immutable"
retry_after_seconds = 2
capacity_returns_503 = true

[health]
first_segment_timeout_seconds = 8.0
stall_timeout_seconds = 6.0
warmup_seconds = 10.0
health_window_seconds = 15.0

[runtime]
ffmpeg_path = "/usr/local/bin/ffmpeg"
ffprobe_path = "/usr/local/bin/ffprobe"
input_realtime = true
poll_interval_ms = 100
startup_timeout_seconds = 20.0
ffmpeg_rw_timeout_ms = 8000
ffmpeg_probesize_bytes = 2097152
ffmpeg_analyzeduration_us = 1500000
upstream_connect_timeout_seconds = 3.0
upstream_read_timeout_seconds = 8.0
error_log_tail_lines = 16
```

> `profile = "compat"` 会恢复 Gate A 之前的默认行为：`segment_seconds=3`、`holdback_seconds=6`、`startup_min_segments=4`、`startup_holdback_seconds=6`、`startup_min_publishable_segments=1`、`segment_retention_seconds=10`、`failed_session_retention_seconds=30`、`same_source_retries=0`（关闭同源快重试）、`failed_idle_retry_initial_seconds=0`（关闭 FailedIdle 后台恢复）、`playlist_wait_seconds=30`、playlist/segment `no-cache`、`capacity_returns_503=false`（容量 409）；同一配置文件中 `profile` 之后显式给出的 key 仍可覆盖。

常用环境变量（均有对应 CLI 参数）：

```text
PUBLIC_URL, PUBLIC_DOMAIN, PUBLIC_PORT
PUBLIC_URL=http://home.lan:28001
IPTV_RS_SEGMENT_SECONDS
IPTV_RS_HOLDBACK_SECONDS
IPTV_RS_STARTUP_MIN_SEGMENTS
IPTV_RS_PLAYLIST_WINDOW_SECONDS
IPTV_RS_IDLE_SECONDS, RTMP_IDLE_TIMEOUT
IPTV_RS_MAX_ACTIVE_PRODUCERS, RTMP_MAX_STREAMS
IPTV_RS_SWITCH_COOLDOWN_SECONDS
IPTV_RS_MAX_AUTO_SWITCHES
IPTV_RS_AUTO_SWITCH_WINDOW_SECONDS
IPTV_RS_FIRST_SEGMENT_TIMEOUT_SECONDS
IPTV_RS_STALL_TIMEOUT_SECONDS
IPTV_RS_WARMUP_SECONDS
IPTV_RS_HEALTH_WINDOW_SECONDS
IPTV_RS_SEGMENT_RETENTION_SECONDS
IPTV_RS_TRANSCODE_MODE, RTMP_TRANSCODE_MODE
IPTV_RS_QSV_HW_DECODE, QSV_HW_DECODE
IPTV_RS_FFMPEG_PATH, IPTV_RS_FFPROBE_PATH
IPTV_RS_INPUT_REALTIME
IPTV_RS_POLL_INTERVAL_MS
IPTV_RS_STARTUP_TIMEOUT_SECONDS
IPTV_RS_RUNTIME_DIR
IPTV_RS_SECRET_STORE_PATH
IPTV_RS_AMBIGUOUS_LEGACY_POLICY
IPTV_RS_HLS_PROFILE
IPTV_RS_STARTUP_HOLDBACK_SECONDS
IPTV_RS_STARTUP_MIN_PUBLISHABLE_SEGMENTS
IPTV_RS_FAILED_SESSION_RETENTION_SECONDS
IPTV_RS_PERSIST_SEQUENCE_STATE
IPTV_RS_SEQUENCE_RESERVATION_BLOCK
IPTV_RS_STATE_DIR
IPTV_RS_NORMALIZE_HEIGHT
IPTV_RS_NORMALIZE_FPS
IPTV_RS_TARGET_AUDIO_CODEC
IPTV_RS_TARGET_AUDIO_RATE
IPTV_RS_TARGET_AUDIO_CHANNELS
IPTV_RS_TARGET_AUDIO_BITRATE_KBPS
IPTV_RS_COPY_VALIDATE_FIRST_SEGMENT
IPTV_RS_COPY_MAX_SEGMENT_SECONDS
IPTV_RS_COPY_MIN_VERIFIED_CANDIDATES
IPTV_RS_DISCONTINUITY_ON_SESSION_START
IPTV_RS_RECONNECT_GRACE_MIN_SECONDS
IPTV_RS_RECONNECT_GRACE_MAX_SECONDS
IPTV_RS_RECONNECT_GRACE_STARTUP_BUDGET_SECONDS
IPTV_RS_SOURCE_RECOVERY_DEADLINE_SECONDS
IPTV_RS_SAME_SOURCE_RETRIES
IPTV_RS_RETRY_BACKOFF_INITIAL_MS
IPTV_RS_RETRY_BACKOFF_MULTIPLIER
IPTV_RS_RETRY_BACKOFF_MAX_MS
IPTV_RS_RETRY_JITTER_PCT
IPTV_RS_FAILED_IDLE_RETRY_INITIAL_SECONDS
IPTV_RS_FAILED_IDLE_RETRY_MAX_SECONDS
IPTV_RS_FAILED_IDLE_RETRY_JITTER_PCT
IPTV_RS_STABLE_RESET_SECONDS
IPTV_RS_PLAYLIST_WAIT_SECONDS
IPTV_RS_PLAYLIST_CACHE_CONTROL
IPTV_RS_SEGMENT_CACHE_CONTROL
IPTV_RS_RETRY_AFTER_SECONDS
IPTV_RS_CAPACITY_RETURNS_503
IPTV_RS_UPSTREAM_CONNECT_TIMEOUT_SECONDS
IPTV_RS_UPSTREAM_READ_TIMEOUT_SECONDS
IPTV_RS_FFMPEG_RW_TIMEOUT_MS
IPTV_RS_FFMPEG_PROBESIZE_BYTES
IPTV_RS_FFMPEG_ANALYZEDURATION_US
IPTV_RS_ERROR_LOG_TAIL_LINES
```

为便于测试，也接受不带前缀的短名：`SEGMENT_SECONDS`、`HOLDBACK_SECONDS`、`STARTUP_MIN_SEGMENTS`、`PLAYLIST_WINDOW_SECONDS`、`IDLE_SECONDS`、`MAX_STREAMS`、`MAX_ACTIVE_PRODUCERS`、`SWITCH_COOLDOWN_SECONDS`、`MAX_AUTO_SWITCHES`、`STALL_TIMEOUT_SECONDS`、`WARMUP_SECONDS`、`TRANSCODE_MODE`、`QSV_HW_DECODE`、`FFMPEG_PATH` 等；`IPTV_RS_*` 优先于短名。

完整 CLI 帮助：`cargo run -- serve --help`。

## 已知差异与未做项（M4 范围）

- **M4 取舍**：本地台标需要人工/外部脚本放入 `logo_dir`，不会自动下载刷新；可选 HTML 状态页（`/ui`）本里程碑未做，保留 `/api/health`、`/api/runtime`、`/api/epg/status`、`/api/update/status` 只读 JSON API；EPG 输出保留 channel/display-name/icon 与 programme 的 title/desc/category，不保留未知扩展 XML 元素；现有 `open_subscribe_logo` 与 `logo_legacy_external` 共同保留旧 logo 行为。
- **与 iptv-api 3.1.0 的非字节级差异**：结果/日志结构兼容消费端字段，但行顺序、空白、`statistic.log` 中文文案与 JSON 字段集合不保证逐字节一致；`result.m3u` 的 `tvg-name` 使用规范化名。
- **历史与冻结**：未实现 `open_history` 的 `cache.gz`/`frozen.gz`、SQLite `channel_results.db`/`rtmp.db`；每轮只使用本轮抓取/白名单/local 候选。
- **未匹配分类**：`open_unmatch_category` 目前不会把未匹配频道输出到 result；未匹配记录始终写 `log/unmatch.*`。
- **测速细节**：广告过滤使用无信号/广告/default_video/cctv_off 以及短 `ENDLIST` 规则；未实现截图、按 host 测速缓存、`open_auto_disable_source`、`location`/`isp` 精确归属地/运营商探测；`speed_mib_s` 为 2s/4MiB 窗口采样估算。
- **本地源范围**：加载模板 URL 与 `local.txt`，未扫描 `config/local/` 目录文件。
- **ffprobe / 候选元数据**：仅在 HLS 未给分辨率且速度达到阈值时调用；直链无分辨率时也会尝试。记录宽高、fps、video/audio codec，以及可得的 profile/level、pix_fmt、位深、B 帧、视频/音频码率、音频采样率/声道；不执行截图。`update` 把它写入 generation 的 `data/candidate-pool.v1.json` + `data/candidate-metadata.json`（镜像到顶层 `data/`）；`Catalog::load` 按 `stable_result_id` 恢复；`candidates.json` 也支持这些字段。缺 metadata 时 auto 策略保守选择 normalize；GOP 等未测得字段保持 `None`，首片 TS 校验为最终权威。
- **时间**：`open_update_time` 与 M4 调度均使用配置 `time_zone`（默认 `Asia/Shanghai`）；跨天 `update_times` 已按该时区计算。
- **重载**：更新后下一条 `/hls/...` 请求会换掉旧 catalog 中的 actor；有活跃流的频道可能短暂重起（M5 生产切换前应再做无损热更新）。
- `serve` 在提供 `--config-dir` 时按 `open_update/update_startup/update_mode` 自动调度；`--update-on-start` 是监听前的显式 full 强制轮次。`check-config --probe` 与 `update` 会真实访问配置的 URL；本地测试只使用 axum mock。
- M2 中转自身限制仍保留：cold switch（无 warm standby）、无 LL-HLS、尚未做 NAS 上 20 路 QSV/7 天稳定性验证；`auto` 已改为按频道保守 copy/normalize（见 §频道 actor 与 `docs/m6-gpu-validation.md`）。
- `source_url` 中 `$` 后的扩展信息按上游语义截断，不进入 ID 和 ffmpeg 输入。
