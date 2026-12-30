# iptv-rs：iptv-api 3.1.0 替换设计（M1）

> 目标：用一个 Rust 服务替代 `iptv-api`、Nginx RTMP、`patch/app.py`、`patch/rtmp.py`、`patch/entrypoint.sh`，在保留现有 TV/EPG/URL 兼容性的前提下，增加同频道多源健康评分、自动切源与 hold-back 缓冲。
> 基线：2026-12-29 只读检查 `home.lan`（NAS `192.168.2.25`）上的生产容器；本文件不修改 NAS 配置、容器或生产文件。逐项证据见 [docs/feature-matrix.md](docs/feature-matrix.md)。
> 引用约定：`NAS:/iptv-api/...` 是容器内上游/挂载源码；`NAS:/vol2/...` 是宿主路径。行号是 2026-12-29 只读核对的基线。

## 1. 现状

### 1.1 部署拓扑（必须保持的入口）

当前生产是三个进程协作：

```text
TV/播放器
  └─ http://home.lan:28000
       ├─ Nginx HTTP :8080（宿主 28000:8080）
       │    ├─ /             -> Flask/Gunicorn 127.0.0.1:5180
       │    ├─ /stat         -> nginx-rtmp 统计 XML
       │    ├─ /hls/*.ts     -> /tmp/hls 静态 MPEG-TS
       │    └─ /hls/*.m3u8   -> Flask /hls_proxy/<id>
       └─ nginx-rtmp :1935（不发布到宿主）
main.py ── 定时更新/测速/写结果/EPG
Gunicorn（1 worker × 8 gthread threads）── HTTP API 与 HLS 起流
```

证据：`NAS:/vol2/1000/docker/jellyfin/docker-compose.yaml:24-49`；`NAS:/iptv-api-entrypoint.sh:17-40`；`NAS:/etc/nginx/nginx.conf.template:1-72`；当前只读进程表。容器镜像为 `iptv-api-qsv:20261228`，运行时版本 `3.1.0`；`patch/entrypoint.sh:40` 已把 Gunicorn 改为 `gthread --threads 8 --workers=1 --timeout=1000`。

当前有效配置（`config.ini` 默认 + `user_config.ini` 覆盖 + Compose 环境变量，详细逐项见矩阵第 3 节）：

- `PUBLIC_URL=http://home.lan:28000`（环境变量覆盖）；`service_port=8080`、`app_port=5180`、`nginx_rtmp_port=1935`。
- `source_file=config/user_demo.txt`、`open_local=True`、`open_subscribe=True`、`open_history=False`、`ipv6_support=True`、`ipv_type=all`、`ipv_type_prefer=auto`。
- `speed_test_mode=full`、`min_resolution=1280x720`、`min_speed=0.7`、`resolution_speed_map=1280x720:0.6,1920x1080:0.9,3840x2160:1.5`、`sort_by=speed,delay`、`output_urls_limit=5`。
- `open_epg=True`、`open_subscribe_epg=False`、`open_m3u_result=True`、`open_update_time=False`。
- `open_rtmp=True`、`rtmp_idle_timeout=60`、`rtmp_max_streams=20`、`rtmp_transcode_mode=auto`。
- `logo_url=http://home.lan:28000/logo`、`open_subscribe_logo=False`；`open_realtime_write=True`、`request_timeout=120`。

### 1.2 当前产物与生产规模

2026-12-29 只读观测到的基线（用于后续差分验收）：

| 项 | 值 |
|---|---:|
| 主结果 | `output/result.txt`：5 个分类、58 个频道、144 条 URL，单频道最多 5 条 |
| HLS 结果 | `output/hls.txt` / `hls.m3u`：58 个频道、144 条 `/hls/<id>.m3u8` |
| EPG | `output/epg/epg.xml`：65 个 `<channel>`、4475 个 `<programme>`；磁盘 `epg.txt` 1 个源 |
| 台标 | `config/logo/`：65 个本地 PNG；`/logo/CCTV-1.png` 200 |
| 源清单 | 10 个 `user_subscribe.txt` URL；`whitelist.txt` 83 条有效条目、50 个频道；`blacklist.txt` 74 个关键字 |
| 数据文件 | `data/channel_results.db` 约 523 MB；`data/rtmp.db` 约 61 KB；`data/cache.gz`/`frozen.gz` 存在但当前 `open_history=False` 不参与更新 |
| 全量更新 | 最近一次约 14 分钟（EPG 21:53 完成，result 22:07 完成）；当前配置重启容器会因 `update_startup=True` 触发全量更新 |
| 活跃流 | 检查时 `/api/rtmp/runtime` 为 0 active、20 可容量 |

证据：`NAS:/vol2/1000/docker/jellyfin/iptv-api/output/` 的当前文件；`NAS:/vol2/.../config/user_config.ini:5-22`；`NAS:/iptv-api/utils/config.py:472-662,725-745`；`NAS:/iptv-api/main.py:598-837,915-966`。

### 1.3 当前端到端链路

1. **订阅抓取**：`user_subscribe.txt`（通过 `get_real_path` 覆盖 `subscribe.txt`）中的 10 个源并发抓取；M3U/TXT 解析后，频道名经 `alias.txt` 归一化为模板主名。未匹配名称默认丢弃（`open_unmatch_category=False`）；订阅源可按 `[WHITELIST]` 标记为白名单来源。证据：`NAS:/iptv-api/updates/subscribe/request.py:65-241`；`NAS:/iptv-api/utils/tools.py:822-829,1271-1336`；`NAS:/iptv-api/utils/alias.py:8-63`。
2. **候选聚合**：模板频道 + `local.txt`/`local/` + `whitelist.txt` + 已有 HLS 结果 + 订阅结果按 `stable_result_id(url, headers)` 去重；应用黑名单、协议、地域、运营商和冻结规则。证据：`NAS:/iptv-api/utils/channel.py:464-616,681-797`；`NAS:/iptv-api/utils/whitelist.py:23-115`；`NAS:/iptv-api/utils/frozen.py:7-60`。
3. **测速/过滤/排序**：`full` 模式对每频道所有非白名单/HLS 候选测速；HLS 取末尾前两个完整分片（`[-3:-1]`，不足回退末尾），按 4 MiB/2s 采样，候选总超时 10s；结果按 `resolution_speed_map`、`min_resolution`/`max_resolution` 过滤，按 `sort_by=speed,delay` 排序；白名单/HLS 始终优先。证据：`NAS:/iptv-api/utils/speed.py:133-211,312-429,697-743`；`NAS:/iptv-api/utils/channel_quality.py:9-75`；`NAS:/iptv-api/utils/channel.py:864-1184`。
4. **输出**：实时/最终写 `result.txt`、`result.m3u`、`ipv4/ipv6`、`hls.txt/m3u`、`result.jsonl`、`statistic.log/jsonl`、`speed_test.log/jsonl`、`unmatch.log/jsonl`，并同步 `channel_results.db` 与 `rtmp.db`。证据：`NAS:/iptv-api/utils/aggregator.py:112-274,362-410`；`NAS:/iptv-api/utils/channel.py:1276-1527`；`NAS:/iptv-api/utils/artifacts.py:13-63`。
5. **观看**：TV 从 `/m3u` 或 `/hls/m3u` 播放列表选择一条 `/hls/<source-id>.m3u8`；Gunicorn `hls_proxy` 查询 `rtmp.db`，用 ffmpeg `-re` 拉源推 RTMP；nginx-rtmp 以 3s 分片写 `/tmp/hls`；客户端再拉 m3u8/ts。证据：`NAS:/vol2/.../patch/app.py:480-545`；`NAS:/vol2/.../patch/rtmp.py:369-588`；`NAS:/etc/nginx/nginx.conf.template:11-71`。

### 1.4 已确认的结构性问题（设计必须解决）

1. **无多源聚合**：每个 `/hls/<id>` 只对应一个源 URL；白名单固定排前且不测速。晚高峰 CCTV-1 的首选白名单源只剩约 0.62x 实时速率，电视不会自动切到其他候选（`chat` 2026-12-29；`NAS:/iptv-api/utils/channel.py:1122-1184`）。
2. **没有 hold-back**：ffmpeg `-re` 把上游速度直接传到输出，源端停顿多久，本地就停顿多久；60s 的 playlist 窗口只在磁盘上，观看端仍读直播边缘（`NAS:/vol2/.../patch/rtmp.py:436-479`；`chat` 2026-12-29）。
3. **HTTP 线程会被起流阻塞**：单 Gunicorn worker 的 8 个 gthread 线程在 `/hls/<id>.m3u8` 中同步等待 ffmpeg/m3u8，最多 30s；并发起流可阻塞 `/m3u`、`/hls/m3u`、运行态 API（`NAS:/vol2/.../patch/app.py:496-545`；`chat` 2026-12-27 故障）。
4. **中转没有细粒度输出控制**：Nginx RTMP 只管切 HLS；Rust 不能在 RTMP 路径中可靠插入 `EXT-X-DISCONTINUITY`、控制 hold-back 或按源切换重置时间轴。
5. **台标响应与本地化目标不一致**： `/m3u`、`/hls/m3u` 的 HTTP 响应强制重写为 `https://live.fanmingming.cn/tv/...`；`/epg/*` 动态图标也使用同一外网 URL；本地 `/logo` 文件不会自动进入这些端点（`NAS:/iptv-api/service/app.py:199-221,326-353`）。这是一个已有行为，需在兼容/修正之间显式决策。
6. **QSV 可启动但可观测性不足**：当前 Compose 已挂 `/dev/dri`，日志显示 `h264_qsv` 进程能够启动；但 encoder 只观察进程 3s 存活，未观察实际帧/分片，且 `h264_vaapi` 虽编入 ffmpeg 却不在优先表（`NAS:/vol2/.../Dockerfile.qsv:1-2`；`NAS:/iptv-api/service/rtmp.py:238-317`；当前 `docker logs`）。

### 1.5 当前中转关键参数（摘要）

- idle：`rtmp_idle_timeout=60s`，每 5s 检查一次；last_access 只在 m3u8 成功读取时刷新，TS 直连不刷新。
- 并发：`rtmp_max_streams=20`，统计 active + starting；满返回 409，没有 LRU 淘汰。Gunicorn 线程数只有 8，实际起流并发还受 HTTP 线程限制。
- 首播：轮询 m3u8 每 0.5s，最多 30s；需要至少 2 个 `#EXTINF` 且末尾不是 `#EXT-X-DISCONTINUITY`；若 ffmpeg 失败但已有旧 m3u8，仍可能返回旧文件。
- copy：视频 `-c:v copy -bsf:v dump_extra`，音频统一 `-c:a aac -b:a 128k -ac 2`。
- transcoding：`auto` 对 >30fps、特定硬编码 ID、或 HEVC/AV1 的浏览器 UA 强制视频转码；优先 `h264_qsv`（`-g 50 -bf 0 -forced_idr 1`），失败依次 NVENC/AMF/libx264；统一 `-force_key_frames expr:gte(t,n_forced*2)`、AAC 2ch/128k；每个 encoder 试运行 3s。一个流启动后输出模式固定，后续客户端 UA 不会改变已有流。
- RTMP：`/tmp/hls`，`hls_fragment 3s`，`hls_playlist_length 60`；注意 `service/nginx.conf.template` 与镜像实际使用的 `/etc/nginx/nginx.conf.template` 是两份文件，当前 Linux 以 `/etc/nginx` 为准。

### 1.6 频道/结果 ID 算法（强制兼容）

上游 `NAS:/iptv-api/utils/identity.py:5-22` 有两个不同的 ID，必须分开实现：

1. **`/hls/<id>.m3u8` 的结果/源 ID（`stable_result_id`）**：

```python
headers_norm = {
    str(k).strip().lower(): str(v).strip()
    for k, v in sorted((headers or {}).items(), key=lambda kv: str(kv[0]).lower())
    if v is not None
}
payload = json.dumps({"url": (url or "").strip(), "headers": headers_norm},
                     ensure_ascii=False, sort_keys=True, separators=(",", ":"))
id = sha256(payload.encode("utf-8")).hexdigest()[:24]
```

   输入 URL 先去掉 `$extra_info`；对非 `whitelist`/`hls` 来源再经 `get_channel_url` 正则提取（`channel.py:518-528`）。空 headers 时 payload 精确为 `{"headers":{},"url":"<url>"}`。已用当前生产验证的空 headers 向量：
   `http://122.136.195.178:8085/hls/1/index.m3u8` → `2db641b54bb7f1bef9abc43f`；
   `http://218.104.239.114:9901/tsfile/live/0001_1.m3u8?key=txiptv&playlive=1&authid=0` → `db67217cdcb6ca70baade04e`。

2. **内部频道 key（`stable_channel_id`）**：`sha256(f"{(category or '').strip()}\x1f{(name or '').strip()}".encode("utf-8")).hexdigest()[:24]`（`identity.py:20-22`），3.1.0 用于数据库频道 key，不用于当前 `/hls/<id>.m3u8`。

3. **EPG/M3U 的 `tvg-id`**：使用 `channel_alias.get_primary(name)`（别名主名），EPG `<channel id>` 同样使用规范化主名（`tools.py:447-456,493`；`updates/epg/tools.py:18-24`）。它不是 SHA ID；别名表、正则、繁简/大小写归一化必须一起保持。

Rust 实现不能只依赖 `serde_json::to_string` 的偶然输出；需要固定键序、Unicode、空格、header 大小写/重复键/None 的 differential tests，保证与 Python 字节级一致。`output/hls.txt` 的 `item['id']` 就是该结果 ID（`channel.py:1330-1332`），`rtmp.db` 也以此 ID 为主键（`patch/rtmp.py:655-681`）。


## 2. Rust 目标架构（推荐）

### 2.1 推荐结论

**推荐采用“单 Rust 二进制（axum）+ 每频道 actor + ffmpeg 子进程直接产出 MPEG-TS 分片 + Rust 生成/管理 HLS playlist 与 hold-back”的方案。最终不保留 nginx-rtmp。**

核心判断：

- Rust 负责：HTTP、配置/兼容层、频道目录、订阅/EPG 更新、测速、候选池、健康评分、切换状态机、playlist 生成、hold-back、分段索引、idle 回收、观测与本地 API。
- ffmpeg 只做它擅长的数据面工作：解封装、解码/转码、AAC 2ch、QSV/软编、MPEG-TS 分片、H.264 Annex-B/`dump_extra` 处理。ffmpeg 的 HLS/RTMP 输出不承担多源仲裁和 hold-back。
- 不在 M2 重写全部 MPEG-TS/解复用/转码逻辑。纯 Rust TS 聚合作为后续优化（HLS copy fast path），与主架构的 `SegmentProducer` 接口兼容即可。

### 2.2 三种方案的评估

| 选项 | 优点 | 主要问题 | 结论 |
|---|---|---|---|
| 保留 nginx-rtmp（对照） | 现网已验证 3s 分片；实现最快；ffmpeg 推 RTMP 简单 | playlist/分段控制权在 nginx；难做 hold-back、动态切源、`EXT-X-DISCONTINUITY`、精确并发/延迟观测；每频道多一个 RTMP 网络跳和 FLV 封装；不能直接解决 Gunicorn 线程阻塞；最终仍要替换 Nginx 与 patch | **不保留**；只能作为短期回退 |
| 方案①：每频道 ffmpeg 直接输出 HLS/TS + Rust playlist/缓冲层 | ffmpeg 负责解封装/编码；Rust 完全控制 playlist、hold-back、切换、idle 与并发；去掉 nginx-rtmp；最容易在 M2 达标 | 每活跃频道一个（必要时一个 standby）ffmpeg 进程；QSV 会话/CPU 需预算；copy 模式要靠 keyframe/分片边界 | **推荐，M2 主方案** |
| 方案②：纯 Rust 拉源 + TS 切片聚合（不靠 ffmpeg 做 copy） | 最低 I/O/进程开销；健康指标可细到分片/包；可做 HLS pass-through；无 ffmpeg 依赖（copy 场景） | 需要实现 MPEG-TS 解复用/重组、PTS/DTS/PCR/CC、AAC/H.264 SPS/PPS、加密 HLS/LL-HLS、异常流修复；转码仍需 ffmpeg；M2 风险过高 | **后期 fast path**：先覆盖已知稳定的 HLS copy 源，复杂源回退方案① |

**为什么不再保留 Nginx RTMP**：RTMP hop 对最终用户无价值，却把 playlist 生命周期交给了 Nginx；Nginx 不能在多源之间维护“健康源—buffer—切换点”的统一状态。去掉它后，Rust 可以直接让 ffmpeg 输出独立 TS 分片，自己维护单调 media sequence、discontinuity sequence、hold-back 窗口和播放期间的源切换。

### 2.3 crate 选型

建议单 crate、单二进制（`src/lib.rs` + `src/main.rs`），必要时 M4 再拆 `iptv-core` / `iptv-media` 子 crate。依赖保持少而可审计：

| 领域 | crate（建议） | 用途/理由 |
|---|---|---|
| 异步运行时 | `tokio`（`rt-multi-thread`, `process`, `sync`, `time`, `fs`, `net`, `signal`） | actor、定时器、ffmpeg 子进程、信号退出 |
| HTTP | `axum` + `tower` + `tower-http`（`cors`, `trace`, `compression`, `fs` 按需） | 兼容现有路由、流式 TS 输出、CORS、优雅关闭 |
| HTTP 客户端 | `reqwest`（`rustls-tls`, `gzip`, `stream`, `http2`） | 订阅/EPG/测速/分片下载；避免 Alpine OpenSSL 依赖；支持自定义 headers/代理 |
| HLS 解析 | `m3u8-rs` | 解析 master/media playlist；**playlist 输出自研 writer**，以精确控制 legacy 字段、`EXT-X-DISCONTINUITY`、`MEDIA-SEQUENCE` |
| 配置 | `configparser`（或 `rust-ini` + 薄兼容层） | 读取现有 `[Settings]` INI、保留 `user_config.ini` 覆盖语义；新增设置放独立 TOML |
| 序列化 | `serde` + `serde_json` | JSON API、JSONL、run_state、RTMP data |
| EPG/XML | `quick-xml` + `flate2`（或 `async-compression`） | 流式解析大 XML、gzip 解压/重压缩、限制 64/256MiB |
| 标识/哈希 | `sha2` + `hex` | `stable_result_id`/`stable_channel_id`；必须做 Python JSON differential test |
| 时间/时区 | `chrono` + `chrono-tz` | scheduler、date/timezone、`Asia/Shanghai` |
| 持久化 | `rusqlite`（bundled SQLite）+ `tokio::task::spawn_blocking` | 小规模健康/候选/运行状态写；避免把 523MB 旧库当运行时状态 |
| 进程/信号 | `tokio::process` + `nix`/`libc`（Unix process group、`prctl`、信号） | 杀 ffmpeg 进程树、父进程死亡清理、超时回收 |
| 可观测性 | `tracing` + `tracing-subscriber` + `tracing-appender` | 结构化日志、runtime JSONL、分源/分频道字段 |
| CLI | `clap` | `run`/`check-config`/`probe-ffmpeg`/`dump-ids` 等运维命令 |
| 测试 | `wiremock` 或 `httpmock`、`tempfile`、`proptest`、`insta` | mock HLS/EPG，golden playlist，ID/自愈算法属性测试 |

可选：`bytes`、`tokio-util`（流和取消令牌）、`mime_guess`、`url`、`percent-encoding`、`async-trait`。不要引入重量级 Web 框架或 Python 运行时依赖。

### 2.4 模块划分

```text
src/
  main.rs                 # CLI、启动、优雅退出、配置 fail-fast
  app.rs                  # axum Router、共享 AppState、端口/路由组装
  config/
    mod.rs                # legacy INI 加载、user_config 覆盖、环境变量覆盖
    compat.rs             # public_url/service_port/app_port 语义
    new_settings.rs       # holdback/health/standby 等新配置（TOML）
  domain/
    channel.rs            # ChannelKey、Channel、别名主名
    source.rs             # CandidateSource、origin、headers、legacy id
    health.rs             # 健康样本、EWMA、评分公式
    playlist.rs           # PublishedSegment、MediaSequence、Discontinuity
  catalog/
    template.rs           # source_file/demo TXT 解析
    local.rs              # local.txt、local/*、$! 白名单
    subscribe.rs          # subscribe/user_subscribe、M3U/TXT 解析
    alias.rs              # alias.txt、OpenCC/正则/大小写归一化
    whitelist.rs          # exact/keywords 语义
    blacklist.rs          # 子串匹配、冻结/退避
    history.rs            # 兼容 open_history（M2 可只读 cache.gz 或禁用）
  update/
    scheduler.rs          # interval/time/startup、时区
    pipeline.rs           # prepare -> fetch -> aggregate -> speedtest -> publish
    output.rs             # result.txt/m3u、hls.txt/m3u、ipv4/ipv6 原子写
    reporters.rs          # 10k 截断的 log/jsonl/run_state
  speedtest/
    mod.rs                # full/quick/manual、并发、目标、超时
    hls.rs                # master/media、末尾前两片、广告过滤
    probe.rs              # ffprobe/ffmpeg metadata
    filter.rs             # resolution/speed map、sort_by
  epg/
    fetch.rs              # epg.txt、重试、gzip、资源限制
    parse.rs              # quick-xml 流式解析
    merge.rs              # 频道匹配、时间窗、优先级去重、T2S
    output.rs             # epg.xml/epg.gz
  hls/
    router.rs             # /hls/<id>.m3u8、/hls/*.ts、logo/EPG 兼容路由
    registry.rs           # legacy source id -> channel actor 映射
    channel_actor.rs      # 每频道 mailbox、候选/健康/切换/idle
    producer.rs           # ffmpeg 子进程监督、分段发现、kill tree
    segment_store.rs      # 磁盘 ring + 内存索引、TTL、原子发布
    playlist_writer.rs    # HLS playlist、sequence、discontinuity、hold-back
    holdback.rs           # 播放边缘/发布延迟/启动填充
  storage/
    sqlite.rs             # 新状态库、候选历史、健康事件、运行状态
    atomic_file.rs        # 临时文件 + rename，保持 Nginx/TV 读取一致性
  http/
    routes.rs             # 所有兼容端点与本地 API
    errors.rs             # JSON/HTML/状态码兼容
    auth.rs               # loopback API 判定，禁止外部改状态
  observability/
    logs.rs               # tracing、runtime.jsonl、统计
    metrics.rs            # 可选 Prometheus/JSON /api/v1/health
  compat/
    ids.rs                # 精确 stable_result_id / stable_channel_id
    logos.rs              # 本地 logo 与公共 logo URL 策略
```

模块边界原则：`domain`/`catalog`/`speedtest`/`epg` 不持有 HTTP 类型；`hls` 只通过 `ChannelActor` mailbox 控流；`update` 只通过文件原子替换和 SQLite 快照把更新结果交给 `hls`；HTTP handler 不直接启动/杀死 ffmpeg。

### 2.5 配置兼容策略

**结论：M2–M5 保留现有 INI 文件作为主配置，不要在迁移中把生产切换到新 YAML/TOML。** 新服务只增加一个可选的、版本独立的新设置文件（建议 `config/iptv-rs.toml`）：

- 继续读取 `config/config.ini`，再读 `config/user_config.ini`（`[Settings]` section 必须存在；当前缺 section 会触发 `ConfigValidationError`，Rust 要做同样 fail-fast）。
- 继续实现 `get_real_path` 的 `user_` 覆盖规则：`config/subscribe.txt` → 存在则优先 `config/user_subscribe.txt`，`demo.txt` → `user_demo.txt` 等同理。
- 继续支持 Compose 环境变量：`PUBLIC_URL`、`PUBLIC_DOMAIN`、`PUBLIC_PORT`（`PUBLIC_PORT` 只影响 URL/`public_port`，不改变容器监听）。环境变量空字符串不要覆盖已有非空 `public_url`。
- 旧键语义全部保留，尤其：`source_file/final_file`、`open_history`、`open_subscribe_epg`、`speed_test_mode`、`resolution_speed_map`、`logo_url`、`open_subscribe_logo`、`rtmp_idle_timeout`、`rtmp_max_streams`、`rtmp_transcode_mode`。
- 新设置仅放 `[hls]`/`[health]`（或 TOML）：`segment_seconds=3`、`holdback_seconds=6`、`startup_segments=4`、`playlist_window_seconds=60`、`idle_seconds=60`、`max_active_producers=20`、`standby_mode=warm|cold`、`switch_cooldown_seconds=30` 等。旧键能映射时优先用旧键，新增能力才用新文件。
- 配置文件格式不应阻断回退：切回旧容器时仍能读取同一份 INI；新服务不向 `config.ini` 回写破坏性字段。

### 2.6 每频道 actor 与并发模型

```text
Client GET /hls/<legacy_id>.m3u8
        │
        ▼
HlsRegistry: legacy_id -> ChannelKey
        │
        ▼ (bounded mpsc command)
ChannelActor(ChannelKey)
  ├─ CandidatePool / HealthEvaluator
  ├─ ActiveProducer (ffmpeg child + stderr/progress supervisor)
  ├─ OptionalStandbyProducer
  ├─ SegmentStore (disk files + in-memory index)
  └─ PlaylistPublisher (hold-back, media sequence, discontinuity)
        │
        ├─ GET playlist -> serialized m3u8
        └─ GET segment -> /tmp/iptv-rs/hls/<channel_key>/<media_seq>.ts
```

- 一个 `ChannelActor` 独占一个频道；每个 actor 有有界 `mpsc::channel`（建议 64），命令：`EnsurePlaying {client_ua}`、`GetPlaylist`、`RecordHealth`、`SwitchSource`、`StopIfIdle`、`Shutdown`。
- actor 内部所有状态变更串行化；网络/ffmpeg/计时器任务只发送消息，不直接改 playlist，避免锁竞争和竞态。
- 全局 `ProducerBudget`（`tokio::sync::Semaphore`）限制 ffmpeg 进程总数；建议 M2 默认 `max_active_producers=20`，另为 standby 设独立小预算（例如最多 4 个 warm standby），不要把 20 个 active + 20 个 standby 同时拉满。
- **idle 回收**：`last_client_access` 由 m3u8 请求刷新（同时可记录 TS 请求）；每 5s 检查一次，超过 `rtmp_idle_timeout`（当前 60s）先停 active，再停 standby，保留 playlist 元数据一小段时间后清理；停止 ffmpeg 要先 `TERM`、等待 3–5s，再 `KILL`，Unix 用 process group 确保子进程不残留。
- 并发优先级：HTTP 请求永远不等待另一个 HTTP 线程上的起流。首次 `EnsurePlaying` 立即返回“缓冲中/已有 playlist”，actor 异步启动；如客户端必须等待，使用独立的短超时（建议 8–15s，不能复用旧 30s 单线程阻塞）。
- 优雅关闭：停止接收新请求 → 通知所有 actor 停止 producer → 删除本地临时分片 → 关闭 SQLite/日志。父进程死亡时子 ffmpeg 通过 `kill_on_drop` 或 `prctl(PR_SET_PDEATHSIG)` 清理。

### 2.7 ffmpeg 子进程与输出 profile

推荐把“源 ingest”与“输出 profile”解耦：

- 一个 `SourceProducer` 负责一个候选 URL：启动 ffmpeg，拉 HLS/RTMP/RTSP/FLV/本地文件，输出独立 MPEG-TS 分片到一个临时目录；输出一个 `SegmentReady` 事件给 channel actor。
- `SegmentProducer` 接口只暴露分片元数据（seq、时长、源 ID、是否独立 keyframe、codec/分辨率/音频参数、到达时间、错误），便于以后替换为纯 Rust pass-through 实现。
- **profile 选择**：每频道在候选池选定后决定统一输出 profile，同一频道内所有源保持同一策略：
  - `copy`：显式 `transcode_mode=copy` 可强制；`auto` 仅在频道**全部**候选具有完整且一致的元数据（规范化 video codec 为 H.264/AVC、width/height、fps，fps 容差 0.01）时选择 copy。缺少任一字段或存在冲突一律归一化，绝不根据“看起来像 H.264”猜测。ffmpeg 视频 `-c:v copy -bsf:v dump_extra`，音频 `-c:a aac -b:a 128k -ac 2`；分片必须从独立 keyframe 开始并包含必要 SPS/PPS。
  - `normalize`：其余情况或显式 `transcode_mode=normalize`。统一转 H.264/AAC 2ch，分辨率不变，帧率固定为 25fps；音频统一 AAC 2ch。
- **QSV 完整硬件管线（M6）**：Linux 启动时分别 smoke test `h264_qsv` 编码和“QSV 解码 + `vpp_qsv` + QSV 编码”。通过后使用 `-init_hw_device qsv=hw -hwaccel qsv -hwaccel_output_format qsv` 解码，`-vf vpp_qsv=framerate=25:format=nv12` 在 QSV 视频内存中完成帧率/格式转换，再 `-c:v h264_qsv`；`-g`/`-bf 0`/`-forced_idr 1`/`-force_key_frames expr:gte(t,n_forced*segment_seconds)` 保持 3s keyframe 对齐。硬解路径不得回落到 CPU `scale`/`hwdownload`，也不要保留 CPU `-r 25`。
- **QSV 回退**：编码 smoke 失败或非 Linux 用 `libx264`；硬解 smoke 失败或 `qsv_hw_decode=false` 用 CPU 解码 + `h264_qsv`；运行时源触发 QSV 解码错误（例如 10bit H.264）时同一源重试一次 CPU 解码 + QSV 编码，再按源健康切源。`--no-qsv-hw-decode` / `IPTV_RS_QSV_HW_DECODE=false` 可用于 A/B 或紧急关闭。
- **音频**：所有 profile 都统一输出 AAC 2ch；copy 视频也转 AAC，解决 AC3/5.1 经 RTMP/TS 无声问题（当前生产已用 `-ac 2` 验证）。
- **首播**：不要把 GOP 设成 250；转码强制每 3s（或 2s 低延迟档）关键帧，copy 模式要求源 keyframe 间隔满足上限；分片文件必须是完整可独立解码的 TS，不能把半写文件暴露给播放器。
- **失败探测**：ffmpeg 进程存活不等于成功。必须观察至少 1 个有效分片、每 3–5s 的 `progress` 心跳、输出时间戳前进；出现立即错误、编码器初始化失败、连续无分片、或首片超时（建议 8s）则标记该源失败并尝试下一个。

### 2.8 HLS 分片存储与 HTTP 输出

- 运行时目录建议 `output/runtime-rs/hls/<channel_key>/` 或 `/tmp/iptv-rs/hls/`，不要复用旧 `/tmp/hls`；每个活跃频道一个目录，分片文件原子 rename 后登记到内存索引。
- 内存只存索引（`Arc<SegmentMeta>`），正文放文件系统 page cache；每个活跃频道的物理保留量建议 `holdback + playlist_window + 2×segment_seconds`（当前约 66–72s），避免 20 频道常驻数百 MB 内存。播放列表返回的 URI 可用 `/hls/<channel_key>/<media_seq>.ts`，同时保留旧 `/hls/<legacy_id>.ts` 路由兼容。
- playlist writer 自己维护：
  - 单调递增 `MEDIA-SEQUENCE`，永不因切源回退；
  - `TARGETDURATION = ceil(max(segment_duration))`，建议 3s 内容为 4s 上限或根据实际 max 动态更新；
  - 每个切源/重建 encoder 的分片前写 `#EXT-X-DISCONTINUITY`；
  - 当滑动窗口淘汰包含 discontinuity 的旧分片时，递增 `#EXT-X-DISCONTINUITY-SEQUENCE`（RFC 8216）；
  - `#EXT-X-INDEPENDENT-SEGMENTS` 可选开启；
  - m3u8 不缓存（`Cache-Control: no-cache`），TS 分片可短缓存/ETag，但不得缓存超过分片有效期。
- 兼容路由：`/hls/<id>.m3u8`、`/hls/<id>.ts`、`/hls/m3u`、`/m3u`、`/txt`、`/content`、`/epg/*`、`/logo/*` 继续由 axum 提供；Nginx 不再需要。旧的 `/stat`、`/stat.xsl`、`/on_done`、`/api/rtmp/*` 在 M2 提供兼容响应（或 410/JSON 兼容层），M5 前再决定是否保留。

## 3. 多源聚合与自动切源算法

### 3.1 候选池模型

每个频道维护 `CandidatePool`，来源包括模板/本地/订阅/历史/白名单/HLS 已有源。候选至少含：

```text
Candidate {
  channel_key            // stable_channel_id(category, primary_name)
  legacy_id               // stable_result_id(url, headers)，用于兼容 URL
  url, headers, origin    // origin ∈ {local, subscribe, whitelist, hls}
  snapshot: SpeedSnapshot  // speed_mib_s, delay_ms, resolution, fps, codecs
  static_flags            // whitelist/blacklist/frozen/manual
  live: HealthState       // EWMA、最近窗口、错误、stall
}
```

`update` 将选中候选的最小元数据（`video_codec/audio_codec/width/height/fps`）写入 `output/data/candidate-metadata.json`，以 `stable_result_id` 为 key；`Catalog::load` 读回并附到 `CandidateSource`。`candidates.json` 也接受同名字段。没有该 sidecar 的旧输出或缺失字段会保守地走 normalize。

- **黑名单是硬过滤**：在任何测速/调度前移除（保留当前 74 个、大小写敏感的子串语义）。
- **白名单是“优先 + 免测速过滤”，不是永久不可切换**：保留白名单条目的初始顺序/最高优先级和免测速过滤语义，但运行时健康评分仍参与；白名单源连续失败时允许切到下一候选。这样既兼容白名单人工选择，又解决“固定第一源卡顿导致电视永远不切”的结构性问题。
- 初始候选排序：白名单/HLS 特殊来源保持优先级；其余用最近快照（`speed` 高、`delay` 低、`resolution` 高）排序，最多取 `output_urls_limit` 个进入“热候选”；其余作为冷备。
- 历史/冻结：保留 3 次失败、60s..24h 指数退避；新服务将健康历史写独立 SQLite（14 天滚动），不依赖 Python pickle `cache.gz`。

### 3.2 每个源的实时健康指标

对每个正在拉取或探针中的源计算以下样本（`α=0.2` EWMA，另保留 15s/5 个分片窗口）：

| 指标 | 定义 | 用途 |
|---|---|---|
| `segment_interval` | 相邻完成分片的墙钟间隔；期望 `T=segment_seconds`（3s） | 发现上游变慢/停顿 |
| `media_delivery_ratio` | `clamp(segment_media_duration / segment_interval, 0, 1)` 的 EWMA | 是否达到实时播放速率（0.5=只能半速） |
| `throughput_ewma` | 分片字节数/墙钟下载时间，MiB/s EWMA；copy 无码率时用历史码率或 `1.5×` 观测码率作目标 | 吞吐不足 |
| `overdue_seconds` / `stall_seconds` | `max(0, now - expected_finish_time)` 及连续无新媒体时间 | 直接反映卡顿 |
| `jitter_ratio` | `abs(interval - T) / T` EWMA | 抖动/不规律 |
| `error_rate` | HTTP 非 200、m3u8 解析、TS 缺失、ffmpeg 解码/封装错误/尝试次数 | 源失效 |
| `buffer_occupancy` | 频道已缓冲但未发布媒体秒数（见 3.5） | 判断还能撑多久、是否必须切源 |

建议健康分（0–100，越高越好）：

```text
delivery = clamp(ewma(media_delivery_ratio), 0, 1)
goodput  = clamp(throughput_ewma / max(target_bitrate, min_bitrate_floor), 0, 1)
stall    = clamp(ewma(overdue_seconds) / 6.0, 0, 1)
jitter   = clamp(ewma(jitter_ratio), 0, 1)
errors   = clamp(ewma(error_rate), 0, 1)

score = 100 * (0.40*delivery + 0.20*goodput
             + 0.20*(1-stall) + 0.10*(1-jitter) + 0.10*(1-errors))
```

- 新源/刚切源首 10s 给 `warmup_grace`，只对硬错误/无分片计时，避免启动抖动导致来回切。
- 保留原始指标和窗口值，不只存一个分数；运维 API 要能看到“为什么切”。
- 对 HLS 源以分片到达和 playlist 更新为准；对 RTMP/RTSP/FLV 源以 ffmpeg `-progress` 的 `out_time_us/total_size/speed` + 分片文件完成事件为准；不要依赖源码注释或进程存在。

### 3.3 切换触发与稳定性控制

**硬失败（允许立即切）**：

- 连续 2 次 HTTP/解析/ffmpeg 失败，或一次明确的 403/404/5xx（对当前源）；
- 首个分片 8s 未到达，或连续 6s 无任何媒体进度；
- `overdue_seconds > 6s` 且频道 `buffer_occupancy < holdback + 3s`（已经快把缓冲耗尽）。

**软失败（需要持续窗口）**：

- 15s 滑动窗口内健康分低于 55，持续 2 个窗口；
- `delivery < 0.85` 或 `goodput < 0.85×target` 持续 15s；
- 窗口内 stall 累计 > 4s，或 jitter > 1.0 且累计 3 个超时分片。

**切换选择与滞后**：

1. 只在备用源 ready（至少 1 个独立分片/首段）或当前源硬失败时切换；
2. 正常优先选 `score` 最高且高于 `active_score + 15` 的候选；白名单仅作为初始优先，不再阻挡切源；
3. 同一频道切源冷却 `30s`；10 分钟内最多 3 次自动切换，之后只允许硬失败或人工操作；
4. 刚切过去的新源若 10s 内硬失败，立即回滚到上一个可用源并增加其失败退避；同一源连续失败 3 次进入冻结（60s、120s、…、24h）；
5. 没有 warm standby 时，冷启动目标并在首片 ready 后切换；冷启动期间的旧缓冲耗尽可接受，但要记录一次 `failover_cold_start` 事件。

### 3.4 切源时的分片/时间戳处理

**硬规则：切换时不能把两个源的 TS 字节流直接拼接成一个连续时间段。**

#### A. copy 模式（视频 `-c:v copy -bsf:v dump_extra`）

- 每个源由独立 ffmpeg/独立 producer 产出 MPEG-TS；只有完成且以 keyframe 开始的分片才进入发布。
- 切源时：
  1. 旧源已完成的最后可用分片保留在 hold-back 窗口；
  2. 新源第一个独立分片前写 `#EXT-X-DISCONTINUITY`；
  3. 新源时间轴从自身/重置后的 PTS 开始，`MEDIA-SEQUENCE` 继续递增，不重置；
  4. 若旧 discontinuity 标记从 60s 窗口滑出，`EXT-X-DISCONTINUITY-SEQUENCE` 递增；
  5. 新分片要保证 PAT/PMT、H.264 SPS/PPS、AAC 配置完整；copy 视频用 `dump_extra`，音频由 ffmpeg 重新编码成 AAC 2ch。
- copy 的前提是频道 profile 一致：若候选之间有 H.264 profile/分辨率/fps/音频差异，直接升级为该频道 `normalize` profile，不要在播放中混用 copy/转码。

#### B. normalize/QSV 模式

- 统一编码参数和分辨率/帧率，降低客户端对参数切换的敏感性；每源重建 encoder 时仍必须写 `EXT-X-DISCONTINUITY`（encoder state、PTS 和参考帧都重置）。
- 每个新源首片前确保 IDR + SPS/PPS；QSV 参数沿用当前补丁的 `-bf 0`/`-forced_idr 1`，并通过首片解码验证；AAC 2ch 重新初始化。
- 切源不复制旧 encoder 的参考帧；旧段留在窗口，之后新段从独立 IDR 开始。即使客户端忽略 discontinuity，统一的 codec/分辨率/audio 也让降级行为更可预测。
- 若客户端 UA 需要兼容模式（当前生产对 HEVC/AV1 浏览器会强制转码），建议在频道级提供 `copy`/`compat` 两个 profile；同一 HLS URL 不应按单个请求 UA 隐式改变输出，避免共享流歧义。

### 3.5 hold-back 缓冲设计

hold-back 是**发布边缘相对最新已完成分片的延迟**，不是额外播放器缓存。目标是让“源短暂停顿”被缓冲吸收，而不是让电视端看到黑屏。

默认建议（M2 可调）：

| 参数 | 默认 | 含义 |
|---|---:|---|
| `segment_seconds` | 3s | 保持现网 TV/EPG 习惯；低延迟档可 2s |
| `holdback_seconds` | 6s（2 个分片） | 最新发布分片落后最新完成分片约 6s |
| `startup_min_segments` | 4（12s） | 启动时先缓冲 4 个分片，再发布最旧 2 个，从而既保持 holdback 又给客户端 2 个起始分片 |
| `playlist_window_seconds` | 60s | 滚动窗口；磁盘可多保留 6–12s 用于切换恢复 |
| `max_holdback_seconds` | 9s | 源刚切/连续抖动时可临时加大，健康稳定后逐步回落；M2 可先固定 6s |

发布算法：

1. 每个完成分片记录 `media_end_time`（基于 media duration 的单调时钟）和 `completed_at`。
2. `publishable = segments where media_end_time <= latest_media_end_time - holdback_seconds`。
3. 启动时等待 `startup_min_segments`（12s）完成，先发布最早的 2 个分片；之后每次有新分片完成，按上述边界推进发布边缘，保证播放器始终有约 `holdback` 的剩余缓冲。
4. 源停顿时，`latest_media_end_time` 不再前进，已发布边缘不倒退；只要 `buffer_occupancy >= holdback`（以及播放器自身缓冲）就可以继续播放。等新源 ready 后，旧缓冲耗尽前写入 discontinuity 并接上新源。
5. 60s 窗口满了后丢弃最旧分片，跳过的 discontinuity 数量写入 `EXT-X-DISCONTINUITY-SEQUENCE`；segment 文件延迟删除，保证已发出的播放列表请求仍可完成 Range/GET。

延迟/首播权衡：

| holdback | 大约首播等待（不含 ffmpeg 启动） | 可吸收源停顿 | 适用 |
|---:|---:|---:|---|
| 0s | 2 个分片约 6s | 0s（当前行为） | 只在极端低延迟需求下 |
| 3s | 约 9s | 1 个分片 | 局域网、源稳定 |
| **6s（推荐）** | **约 12s** | **约 2 个分片** | 家庭电视/晚高峰 |
| 9–12s | 约 15–18s | 3–4 个分片 | 上游波动大、可接受更高直播延迟 |

当前链路历史上曾因 QSV/GOP 启动慢与等待 2 个分片导致首播不稳定（补丁已尝试缩短 GOP，但仍需在真实流上验证）；新方案用固定 `startup_min_segments=4` 将首播稳定在约 12s + ffmpeg 启动，换来 6s 抗抖动。若用户更重视秒开，可把 `holdback=3s` 作为可配置档，不建议 0s。

### 3.6 状态机

```text
Idle
  └─ EnsurePlaying -> ProbingPool
ProbingPool
  ├─ 候选快照全部不可用 -> FailedIdle（保留诊断）
  └─ 选出 active + 可选 standby -> Starting
Starting
  ├─ active 首片 ready 且缓冲足 -> Buffering -> Playing
  └─ 启动超时/硬错误 -> 尝试下一候选
Playing
  ├─ 软健康下降 -> Degraded（继续发布 hold-back，启动/等待 warm standby）
  ├─ 硬失败/缓冲不足 -> Switching
  └─ 无客户端访问超过 idle -> Stopping -> Idle
Switching
  ├─ 新源首片 ready -> Playing（写 EXT-X-DISCONTINUITY）
  └─ 新源失败/冷却 -> 回滚或 FailedIdle
```

## 4. 兼容性与并行切换方案

### 4.1 URL、端口、文件、ID 兼容

- **端口**：M2–M4 继续对外使用 `28000:8080` 语义；新二进制默认可监听 `0.0.0.0:28000`（由 Compose 端口映射或监听 8080，保持一致）。内部不需要 `5180`/`1935`；旧端口可由兼容配置留空。
- **路径**：保留 `output/result.txt`、`result.m3u`、`hls.txt`、`hls.m3u`、`ipv4/`、`ipv6/`、`epg/epg.xml.gz`、`config/`、`/logo`、`/log/*`。新运行时 HLS 默认放独立目录，避免覆盖旧 `/tmp/hls`。
- **公共 URL**：继续用 `PUBLIC_URL=http://home.lan:28000` 生成 M3U/EPG/logo URL；验证实例通过 `PUBLIC_URL=http://home.lan:28001` 生成隔离 URL。
- **ID**：M2 对外 `/hls/<id>.m3u8` 默认保留 `stable_result_id(url, headers)` 的 24 位 SHA-256 前 24 hex；内部 `ChannelKey` 用 `stable_channel_id(category, name)`。新 playlist 可以新增 canonical `/v2/hls/<channel_key>.m3u8`，但在确认 TV 缓存/旧书签前不要替换旧 URL。
- **M3U**：保留 `tvg-id`=别名主名、`tvg-name`、`tvg-logo`、`group-title`、`x-tvg-url` 和 `#EXTVLCOPT` 透传语义；`/m3u` 是否继续强制外网 logo 必须配置化，默认建议修正为本地 `/logo`，同时提供 legacy 开关。
- **旧兼容端点**：`/stat` 可返回兼容 XML（空 `<rtmp/>`）或明确 410；`/on_done` 可返回 200 空；`/api/rtmp/*` 如 TV 不使用，提供 410/JSON 说明，避免外部误操作。切换前先用访问日志确认无人依赖这些端点。

### 4.2 用 28001 并行验证

1. Compose 增加一个独立服务（先不替换 `iptv-api`）：镜像 `iptv-rs:dev`，端口 `28001:28000`，只读挂载现有 `config/`（或挂载同一配置但只读），写独立 `output-rs/`、`state-rs/`、`runtime-rs/`；环境变量设
   `PUBLIC_URL=http://home.lan:28001`、`PUBLIC_PORT=28001`。
2. 启动时跑 `iptv-rs check-config --compare /iptv-api/config`：核对 INI 合并、10 个订阅源、83 条白名单、74 条黑名单、频道模板 58/65 个频道，检查不写生产文件。
3. 对同一频道、同一源做 **ID 差分**：生成 `stable_result_id` 对照表，要求 100% 一致；用一个只读脚本对当前 `hls.txt` 前 20 个 ID 验证。
4. 先用 mock HLS 服务器（可控停顿、慢速、404、切源）验收 hold-back/切换，再让真实 TV 手动指到 `28001` 验证 5–10 个频道；不要修改 28000 的任何文件。
5. 并行至少覆盖一个晚高峰（19:00–22:00）和一个正常时段；记录频道可用率、首次出片时间、暂停/切换次数、卡顿秒数、QSV 会话、CPU/RSS、日志错误。
6. 通过后把 Compose 的 `28000:8080` 切换到新服务（或让新服务直接监听 28000），保留旧容器/镜像和配置备份，回滚步骤不超过 5 分钟；稳定 7 天后再移除 Nginx/patch 文件与旧 `iptv-api` 容器。

## 5. 里程碑与验收标准

### M2：中转 + 多源 + hold-back

交付：新二进制可监听验证端口；完成兼容的 `/hls/<id>.m3u8`、TS、`/m3u`、`/hls/m3u`、`/txt`；每频道 actor、ffmpeg 子进程监督、候选池、健康评分、自动切换、hold-back、idle 回收。

验收：

- [ ] 同一频道连续播放 20 分钟，模拟停顿 6s 内无客户端中断；模拟 10s 停顿能在 6s hold-back 下切到备用源，切换点出现且仅出现 `#EXT-X-DISCONTINUITY`，新分片可独立解码；
- [ ] copy 路径 `dump_extra` + AAC 2ch 可播放；QSV 转码与 libx264 fallback 均可启动；3 个同时流不阻塞 HTTP 管理请求；
- [ ] 20 个 active 流预算下超限返回可读 409/503，不泄漏 ffmpeg；idle 60s 后进程消失，再请求可重新起流；
- [ ] 旧 20 个 ID 向量 100% 匹配；旧路径 `/hls/<id>.m3u8`、`/hls/<id>.ts` 的播放 URL 不变；
- [ ] 运行 1 小时无 ffmpeg 僵尸、无 TS 截断、无跨源 PTS 直接拼接。

### M3：测速、过滤、排序与候选健康集成

交付：Rust 版 `full/quick/manual` 测速；M3U/TXT/订阅解析；`min_resolution`、`min_speed`、`resolution_speed_map`、`sort_by`、`ipv4/ipv6`；将测速快照接入候选池初始排序；写 `result.txt/m3u`、`hls.txt/m3u`、`result.jsonl`、`speed_test.jsonl`、`statistic.*`、`run_state.json`。

验收：

- [ ] 当前 10 个订阅源、83 条白名单、74 个黑名单的真实数据差分：频道数、每频道候选数、黑名单 0 命中、白名单置前、普通频道不超过 5 条；
- [ ] 以固定 HTTP fixture 覆盖 master/media HLS、末尾前两片与不足回退、4MiB/2s、10s 总超时、广告关键字/≤90s ENDLIST、ffprobe 回退；
- [ ] `full` 约 3000 候选在当前机器 20 分钟内完成，结果排序确定；`speed` 降序 + `delay` 升序与 Python 基线一致；
- [ ] `min_resolution=1280x720`、`min_speed=0.7`、当前 resolution map 的过滤结果可复现；IPv4/IPv6 输出分类一致；
- [ ] `open_history=False` 时旧 `cache.gz` 不回流；黑名单/冻结/重试不产生重复候选。

### M4：EPG、台标、日志、调度与运维 UI

交付：EPG 源抓取/流式解析/去重/输出；本地 logo 与 `/logo` 兼容；完整日志 JSONL/text；scheduler interval/time/startup；配置校验与热加载策略；最小运维 UI/API（是否做 UI 见风险）。

验收：

- [ ] 当前 `epg.txt` 1 源得到 ≥65 频道、约 4475 programme；`/epg/epg.xml` 和 `/epg/epg.gz` 为有效 XML/gzip，频道 id 与 M3U `tvg-id` 对齐；
- [ ] 资源上限 64MiB compressed / 256MiB decompressed / 500k programmes 有单元测试；失败重试不阻塞更新主流程；
- [ ] `/logo/<name>.png` 200、缺失 404；M3U/EPG 的 logo 默认指向本地 `/logo`（或显式 legacy 开关保留旧外网行为）；
- [ ] `open_update_time`、`open_m3u_result`、`open_epg`、`open_subscribe_epg`、`update_mode/interval/times/time_zone` 行为可测；重启触发 `update_startup`；
- [ ] 10k 截断、`run_state`、`/log/*` 的 200/404/202/503/409 与当前一致；
- [ ] 给出健康/候选/切源原因的本机只读 JSON API；不提供脚本依赖；如做 UI，则为零外部依赖的服务端渲染/最小前端（风险未决）。

### M5：并行验证 → 生产切换

交付：28001 并行实例、差分/压测/晚高峰观察报告、切换与回滚脚本（只读生产阶段不执行）、最终 Compose/镜像。

验收：

- [ ] 28001 与 28000 使用同一份只读配置，连续 24–72 小时（至少覆盖一次晚高峰）核心频道可用率不低于基线；
- [ ] 自动切源事件均有原因、源、耗时、前后健康分；hold-back 下源端短停顿不产生客户端黑屏；无跨源解码错误；
- [ ] 资源：RSS、CPU、QSV 会话、ffmpeg 进程数、TS 磁盘峰值均在上限内；20 并发/8 起流不阻塞 Web/API；
- [ ] 用真实 TV/播放器覆盖至少 5 个频道和 2 个客户端类型；M3U/EPG/logo/URL 可正常加载；
- [ ] 切换 28000 后 5 分钟内可回滚到旧容器；稳定 7 天后删除 nginx-rtmp、`patch/*` 和旧 `iptv-api`。

## 6. 风险与未决问题

1. **QSV 硬件解码与长期稳定性**：M6 已在 NAS ffmpeg 8.1.4 实测 QSV 解码 + `vpp_qsv` + `h264_qsv` 编码，3/5 路 normalize 并发 CPU 约 41.5%/63.1%（同方法旧 `iptv-rs:m6` 约 149.9%/202.5%），10-bit 源可自动回退 CPU 解码 + QSV 编码（见 `docs/m6-gpu-validation.md`）。QSV session 上限、iHD/oneVPL 驱动升级、GPU 与 Jellyfin 共享、20 路/7 天稳定性仍是后续验证项；启动 smoke test、逐源回退和实际 pipeline 日志已保留。
2. **可靠测速 ≠ 真实观看质量**：当前 2 秒/4MiB/末尾前两片测速无法判断晚高峰抖动、假台、循环台、占位画面、域名/TLS 波动。需要把实时分片健康、历史成功率、人工/截图/内容识别（后续）分开；不能把测速分数当作实时健康分。
3. **hold-back 与首播/直播实时性的权衡**：6s holdback 会增加首播约 6s；不同电视客户端自己的缓冲、暂停、时移能力不同；若客户端频繁重新拉 m3u8，需保证 `MEDIA-SEQUENCE` 单调、segment URI 稳定和窗口淘汰正确。建议把 `holdback_seconds/startup_segments` 做成运维可调并观察端到端起播时间。
4. **copy 模式的跨源兼容**：不同 H.264 profile、SPS/PPS、fps、分辨率、AAC 参数会在 `EXT-X-DISCONTINUITY` 后考验客户端。M6 的 `auto` 只对完整且一致的 H.264 codec/分辨率/fps metadata 走 copy，缺失/冲突保守 normalize，并保留显式 copy override；当前 metadata 不含 H.264 profile/SPS/PPS，因此仍无法穷尽所有跨源差异。若电视/APP 对 discontinuity 处理不完善，生产可继续显式使用 normalize。
5. **纯 Rust TS 聚合的成本**：M2 不建议自己实现完整 TS PTS/DTS/加密 HLS；`m3u8-rs` 只负责 playlist 解析，不等于 TS/fMP4 解复用器。后续 fast path 只对已验证的 HLS copy 源开放，异常时立刻回退 ffmpeg。
6. **Logo/台标行为是现网隐藏兼容点**：当前 HTTP `/m3u`/`/hls/m3u` 硬编码重写外网 logo，`/epg/*` 也只对本地已有 logo 文件加外网图标；Rust 若改为本地 `/logo`，可能导致电视端 logo 变化，需要和用户确认是否作为修复还是严格 parity。
7. **无脚本 UI/运维界面**：当前容器没有面向用户的交互式 Web UI（`desktop_ui` 存在于上游但未启用），配置和日志操作依赖容器/脚本；如果要求“不用脚本也能改源、看健康、手动切源”，M4 必须增加一个零外部依赖的内嵌 UI（或只提供严格只读状态页 + JSON API）。这一点是产品未决问题，不应在 M2 自行扩大范围。
8. **假源/错台与内容合规**：测速、黑名单和健康评分只能判断“可达/速度”，无法可靠识别占位画面、别的台、纯音频或版权风险；现有 `whitelist.txt`/`blacklist.txt` 的人工核验仍是必要输入。是否引入截图/OCR/内容指纹需要单独评估。
9. **安全与资源边界**：订阅/EPG URL 来自配置，服务会主动访问任意 URL；Rust 需要限制/记录出站、限制响应大小、超时、重定向次数，避免 SSRF/内存放大。`rtmp.db`/`channel_results.db` 当前 523MB，需新库 schema 和保留策略。
10. **镜像可复现性**：`patch/Dockerfile.qsv:1` 使用 `FROM guovern/iptv-api:latest`，而当前运行版本是 3.1.0；Rust 镜像应固定 digest/版本，单独记录 ffmpeg 版本和 QSV 固件条件。旧服务回滚镜像需要保留。
11. **调度/时钟边界**：`update_interval=12` 是“上一轮结束后 + 12h”，不是固定整点；时区/夏令时和长更新耗时会让下一轮偏移。M4 要把调度语义连同 `update_startup` 精确移植并测试。
12. **TV 端行为差异**：当前 `hls.m3u` 每频道最多 5 条 URL，但播放器通常只选第一条；新聚合方案若仍让播放器选源，就不会自动切源。M2 必须确保每条兼容 URL 内部都路由到同一频道 actor（不能在播放器层才失败），并决定是否输出一条 canonical URL。

## 7. 关键决策记录（M1 结束时）

| 决策 | 结论 |
|---|---|
| 是否保留 nginx-rtmp | 不保留；M2 起用 Rust playlist + ffmpeg 直接 TS 分片 |
| 数据面实现 | ffmpeg 子进程为主，纯 Rust HLS/TS fast path 作为后续优化 |
| 配置格式 | 保留 INI + user_config/env 覆盖；新增设置独立 TOML；不强制迁移 YAML |
| ID 兼容 | `/hls/<id>` 保留 `stable_result_id(url, headers)`；内部频道用 `stable_channel_id`；EPG 用别名主名 |
| 多源策略 | 白名单是初始优先/免测速过滤，不是永久不可切换；健康评分驱动回退 |
| hold-back | 默认 3s 分片、6s holdback、4 分片启动填充、60s 窗口；可配置 |
| 切换时间轴 | 任何切源都写 `EXT-X-DISCONTINUITY` 并推进 sequence；copy/转码不混用同一频道 |
| 验证方式 | 28001 独立端口/输出目录并行，先 ID/结果差分，再晚高峰真实 TV 验证 |
