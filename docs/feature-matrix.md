# iptv-api 3.1.0 功能清点与兼容性矩阵

> 基线时间：2026-12-29（Asia/Shanghai）。本文件是对 NAS 生产部署的只读清点结果，供 M1 架构设计和后续 Rust parity 验收使用。
> 引用约定：`NAS:/iptv-api/...` 指运行容器内的上游/挂载源码；`NAS:/vol2/...` 指 NAS 宿主机路径；`chat:` 指任务给定的背景证据（`iptv-api.md` 与 2026-12-29 实测记录）。未明确写出“当前生效”的值，均来自 `config.ini` 默认值。

## 1. 运行拓扑与现状事实

| 项 | 现状 | 证据 |
|---|---|---|
| 容器/镜像 | `iptv-api`，`iptv-api-qsv:20261228`，运行时 `version.json` 为 3.1.0 | `NAS:/vol2/1000/docker/jellyfin/docker-compose.yaml:24-49`；容器内 `/iptv-api/version.json` |
| Compose 端口 | 宿主 `28000:8080`；容器内 Nginx HTTP `8080`，Flask/Gunicorn `5180`，RTMP `1935`（未发布到宿主） | 同上；`NAS:/iptv-api-entrypoint.sh:17-40`；`NAS:/etc/nginx/nginx.conf.template:26-71` |
| 进程 | PID 1 为 Gunicorn（`--workers=1 --worker-class gthread --threads 8 --timeout=1000`）；另有 `main.py` 更新进程；Nginx master/worker | `NAS:/vol2/.../patch/entrypoint.sh:36-40`；只读 `ps -ef` |
| 公共地址 | 环境变量 `PUBLIC_URL=http://home.lan:28000`、`PUBLIC_DOMAIN=home.lan`、`PUBLIC_PORT=28000` 覆盖 INI 的空值/本机探测值 | `docker-compose.yaml:33-37`；`NAS:/iptv-api/utils/config.py:669-699`；`tools.py:410-418` |
| GPU 设备 | Compose 已挂载 `/dev/dri` 和 `video=44`、`render=105`；容器可见 `card1`、`renderD128`；ffmpeg 8.1.2 编入 `h264_qsv`、`h264_vaapi`；日志显示 `h264_qsv` 曾成功启动 | `docker-compose.yaml:44-48`；容器 `ls -l /dev/dri`、`ffmpeg -encoders`；`docker logs iptv-api`（2026-12-28/29） |
| 当前更新产物 | `output/result.txt`：5 个分类、58 个频道、144 条 URL，单频道最多 5 条；`hls.txt` 同为 58/144；`output/log/result.jsonl` 为本次有效测速记录 | `NAS:/vol2/1000/docker/jellyfin/iptv-api/output/` 实测统计 |
| 当前 EPG/台标 | 磁盘 `epg.xml` 65 个频道、4475 个 programme；本地 `config/logo/` 65 个 PNG；`epg.txt` 只有 `http://epg.51zmt.top:8000/e.xml.gz` 一个源 | `config/epg.txt:4`；`output/epg/epg.xml`；`find config/logo` |
| 当前列表规模 | `whitelist.txt` 有 83 条有效条目、覆盖 50 个频道；`blacklist.txt` 有 74 条有效关键字；`user_subscribe.txt` 有 10 个订阅源（通过 `user_` 覆盖规则生效） | `config/whitelist.txt`、`blacklist.txt`、`user_subscribe.txt`、`user_demo.txt` 实测统计；`tools.py:822-829,1271-1336` |
| QSV 当前状态 | 可执行文件有 QSV encoder；`rtmp.py` 优先顺序为 `h264_qsv, h264_nvenc, h264_amf, libx264`，实际不尝试已有的 `h264_vaapi` | `NAS:/iptv-api/service/rtmp.py:238-317` |
| 已知运行问题 | 晚高峰单个白名单源卡顿会直接传导给电视；白名单不参与测速且固定排前；Gunicorn 单 worker/8 线程会在起流等待时阻塞其他 HTTP；台标 HTTP 响应被硬编码重写为外网 `live.fanmingming.cn` | `chat` 2026-12-29 记录；`NAS:/iptv-api/service/app.py:199-255`；`NAS:/iptv-api/service/rtmp.py:633-650` |

## 2. 对外 HTTP 端点

### 2.1 Nginx location（先于 Flask 的入口层）

实际配置来自镜像内 `/etc/nginx/nginx.conf.template`（由 entrypoint 渲染）；`/iptv-api/service/nginx.conf.template` 是另一份模板，当前 Linux 容器入口不使用它。

| 匹配 | 处理 | 输出/状态 |
|---|---|---|
| `location /` | `proxy_pass http://127.0.0.1:5180`，转发 Host/X-Real-IP/XFF/X-Forwarded-Proto | 交给 Flask；成功响应由 Nginx 加 `Access-Control-Allow-Origin: *`（配置未使用 `always`） |
| `location /stat` | `rtmp_stat all`；配置 `rtmp_stat_stylesheet stat.xsl` | 200 XML（`text/xml`）；无 CORS header；无流时仍为 200 的空/静态统计 XML |
| `location /stat.xsl` | `root /usr/local/nginx/html` | 200 XSL；实测 Nginx 返回 `Content-Type: text/plain`；无 CORS |
| `location ~ ^/hls/(.+)\.ts$` | `root /tmp`，实际读取 `/tmp/hls` 分片 | 200 静态 TS（`video/mp2t`），不存在为 404；`expires -1`，CORS `*`；支持 HEAD/Range 由 Nginx 处理 |
| `location ~ ^/hls/(.+)\.m3u8$` | `proxy_pass http://127.0.0.1:5180/hls_proxy/$1`，保留 Host/X-Real-IP/XFF | 状态码由 `hls_proxy` 决定；成功为 200 `application/vnd.apple.mpegurl`；CORS `*` |

### 2.2 Flask/app.py route（完整清单）

| 方法与路径 | 处理/来源 | 成功输出/格式 | 失败/边界状态 |
|---|---|---|---|
| `GET /` | `show_index`，按 `open_m3u_result` 选择 `result.m3u` 或 `result.txt` | 当前为 200 附件 `result.m3u`（`application/vnd.apple.mpegurl`）；若关闭 M3U 则内联 `text/plain` result.txt | 文件缺失/空：按 `run_state` 返回 JSON 状态（见 2.3） |
| `GET /txt` | `show_txt` | 200 内联 `text/plain; charset=utf-8`，`output/result.txt` | 同上 |
| `GET /ipv4/txt`、`GET /ipv6/txt` | 分协议结果文本 | 200 内联 `text/plain`，`output/{ipv4,ipv6}/result.txt` | 同上 |
| `GET /hls` | `show_hls`，按 `open_m3u_result` | 当前 200 附件 `output/hls.m3u`；关闭 M3U 时为 `text/plain` `hls.txt` | 同上 |
| `GET /hls/txt`、`GET /hls/ipv4/txt`、`GET /hls/ipv6/txt` | HLS 结果文本 | 200 内联 `text/plain`，分别为 `output/hls.txt`、`output/ipv4/hls.txt`、`output/ipv6/hls.txt` | 同上 |
| `GET /m3u` | 读取 `output/result.m3u`，`rewrite_m3u_logo_urls` 重写所有 `tvg-logo` | 200 `application/vnd.apple.mpegurl`，`Content-Disposition: attachment; filename=result.m3u`；当前 logo 被改成 `https://live.fanmingming.cn/tv/...` | 文件不可读时回退 `get_result_file_content`；空文件仍可能返回 200 空响应 |
| `GET /hls/m3u` | 读取 `output/hls.m3u` 并同样重写 logo | 200 附件 `hls.m3u`，`application/vnd.apple.mpegurl` | 同上 |
| `GET /ipv4/m3u`、`GET /ipv6/m3u` | 对应 result M3U 文件 | 200 附件（由 `get_result_file_content` 判定）；不经过 `rewrite_m3u_logo_urls` | 同上 |
| `GET /ipv4`、`GET /ipv6` | 对应协议的 result，按 `open_m3u_result` 选 m3u/txt | 当前 200 附件 M3U | 同上 |
| `GET /hls/ipv4`、`GET /hls/ipv6` | 对应协议的 HLS result，按 `open_m3u_result` | 当前 200 附件 M3U | 同上 |
| `GET /hls/ipv4/m3u`、`GET /hls/ipv6/m3u` | 对应 HLS M3U 文件 | 200 附件 `application/vnd.apple.mpegurl` | 同上 |
| `GET /content` | `show_content=True`，按 `open_m3u_result` 选 result m3u/txt | 200 内联 `text/plain; charset=utf-8`，即使内容是 M3U（实测 `result.m3u` 内容） | 文件缺失时仍按 2.3 JSON |
| `GET /favicon.ico` | bundled favicon | 200 `image/vnd.microsoft.icon` | 资源缺失为 404/500 |
| `GET /logo/<path:filename>` | 在 `config/logo` 目录查文件，`werkzeug.secure_filename(..., allow_unicode=True)` | 200，按扩展名推断（PNG 为 `image/png`），`Content-Disposition: inline` | 空/清洗后空：400 JSON `{"error":"filename required"}`；文件不存在：404 JSON `{"error":"logo not found"}` |
| `GET /epg/epg.xml` | `_build_epg_with_icons()` 动态解析 `output/epg/epg.xml`，为存在本地 logo 的频道补/改 `icon` | 200 `text/xml; charset=utf-8`，附件 `epg.xml`；实测 699226 字节 | XML 解析失败时回退原文件或 2.3 JSON；无 logo 时不强行设图标 |
| `GET /epg/epg.gz` | 对 `_build_epg_with_icons()` 的 XML 做 gzip（level 9, mtime 0） | 200 `application/gzip`，附件 `epg.gz`；实测 59874 字节 | 原 EPG 不可解析时回退 `epg.gz` 文件或 2.3 JSON |
| `GET /log/result` | `result.log` 或 `result.jsonl`（`?format=json` / `jsonl` / `ndjson`） | 200；默认 `text/plain`，JSONL `application/x-ndjson` | 文件缺失/空按 `run_state` 返回 JSON（2.3） |
| `GET /log/speed-test` | `speed_test.log` / `speed_test.jsonl` | 同上 | 同上 |
| `GET /log/statistic` | `statistic.log` / `statistic.jsonl` | 同上 | 同上 |
| `GET /log/unmatch` | `unmatch.log` / `unmatch.jsonl` | 同上 | 同上 |
| `GET /hls_proxy/<channel_id>` | **app 内部路由，也会经 Nginx `location /` 对外可达**；启动/复用该 source id 的 HLS 转发并等待 m3u8 | 200 `application/vnd.apple.mpegurl`，返回 `/tmp/hls/<id>.m3u8` 字节；成功后更新 last_access | `channel_id` 空 400 JSON；容量满 409 JSON（含 `error_code=capacity_reached` 等容量字段）；30s 后无 m3u8 503 JSON；读文件失败 500 JSON；未找到源/ffmpeg 失败且不满容量时会等待后 503；只支持 GET（POST 405） |
| `POST /on_done` | Nginx RTMP `on_done` 回调；读取表单 `name` | 200 空响应，仅日志 | 无业务失败返回；外部可 POST，无鉴权 |
| `POST /api/rtmp/streams/<channel_id>/<action>` | 仅 loopback；`action ∈ {start,stop,restart}` | 202 JSON：start/restart 含 `channel_id, action, accepted, status` + 容量快照（`max_streams, active_count, starting_count, available_slots, active_streams, starting_streams`）；stop 为 `{channel_id, action, accepted:true}` | 非本机 403 JSON；非法 action 400 JSON；容量满 409 JSON（含 `error_code: capacity_reached`） |
| `GET /api/rtmp/runtime` | 仅 loopback；返回 `sampled_at, idle_timeout, streams{id:{last_access,idle_timeout,idle_remaining}}, max_streams, active_count, starting_count, available_slots, active_streams, starting_streams` | 200 JSON | 非本机 403 JSON |
| `POST /api/rtmp/shutdown` | 仅 loopback；停止全部 ffmpeg，尝试停 managed Nginx | 200 `{"stopped":true}` | 非本机 403 JSON；Linux 当前 Nginx 由 entrypoint 启，`_nginx_started_by_app=false`，不会真正杀 Nginx |
| `GET /api/runtime/identity` | 仅 loopback；返回 `service, pid, parent_pid, parent_alive, started_at, version, build_revision` | 200 JSON | 非本机 403 JSON |

> 只读实测：当前 `/`、`/txt`、`/m3u`、`/hls`、`/hls/m3u`、`/content`、`/ipv4*`、`/hls/ipv4*`、`/epg/*`、`/logo/CCTV-1.png`、`/favicon.ico`、`/stat`、`/stat.xsl` 均为 200；`/api/*` 经公网入口因 X-Real-IP 非 loopback 为 403；`/notfound` 为 404。

### 2.3 结果/日志文件缺失时的统一状态 JSON

`get_result_file_content`（`NAS:/iptv-api/utils/tools.py:533-577`）和 `_show_log_file`（`app.py:448-477`）都会读取 `output/data/run_state.json`；文件为空或不存在时返回：

```json
{"status": "<run_state.status>", "message": "<按语言本地化的提示>"}
```

状态映射：

| `run_state.status` | HTTP 状态 | 结果提示键 | 日志提示键 |
|---|---:|---|---|
| `never_run` | 404 | `msg.result_empty_never` | `msg.log_empty_never` |
| `running` | 202 | `msg.result_empty_running` | `msg.log_empty_running` |
| `completed` | 404 | `msg.result_empty`（通用） | `msg.log_empty`（通用） |
| `completed_empty` | 404 | `msg.result_empty_after_run` | `msg.log_empty_after_run` |
| `failed` | 503 | `msg.result_empty_failed` | `msg.log_empty_failed` |
| `cancelled` | 409 | `msg.result_empty_cancelled` | `msg.log_empty_cancelled` |
| 其它 | 404 | `msg.result_empty` | `msg.log_empty` |

`result.jsonl`/`statistic.jsonl` 截断规则：`ArtifactWriter` 最多写 10000 条；超过时追加 `event:"artifact.truncated"` 记录（`utils/artifacts.py:13-63`）。

## 3. 配置项：默认值、当前生效值与含义

当前 `config.ini` 是上游 3.1.0 基线，`user_config.ini` 以 `[Settings]` 覆盖（`config.py:754-794`），之后再做环境变量覆盖（`config.py:796-813`）。下表“config.ini 默认”指当前 NAS 上 `config/config.ini` 的值；`utils/config.py` 的代码 fallback 个别键更旧（例如 `min_resolution`/`max_resolution` fallback 为 `1920x1080`），最终以“当前生效”列和实机 `ConfigManager` 为准。`get_real_path` 对 `config/foo` 会优先使用同目录的 `config/user_foo`（`utils/tools.py:822-829`），因此 `user_subscribe.txt`、`user_demo.txt`、`user_config.ini` 是当前生效文件。

### 3.1 全局与输出开关

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `open_update` | True | True | 总更新开关；false 时更新/测速停止，容器 HTTP 仍运行 |
| `open_unmatch_category` | False | False | 未匹配频道是否进入独立分类；进入后不测速、无限制输出 |
| `open_empty_category` | False | False | 结果底部是否显示无结果频道分类 |
| `open_update_time` | True | **False** | 是否在 result.txt 插入更新时间分类；不影响调度器定时 |
| `open_url_info` | False | False | 是否在 URL 后附加来源/分辨率等 `$extra_info`（已有 `$` 时用 `-`） |
| `open_epg` | True | True | 是否抓取 EPG、在 M3U 写 `x-tvg-url`、生成 EPG |
| `open_subscribe_epg` | False | False | 从订阅 M3U 声明中提取额外 EPG，并与 `epg.txt` 合并；当前关闭 |
| `open_m3u_result` | True | True | 是否生成 `result.m3u` 并让根路由/聚合路由优先返回 M3U |
| `output_urls_limit` | 5 | 5 | 每个普通频道的 URL 上限（当前最大 5） |
| `urls_limit` | 5 | 5 | 旧版兼容别名；当前 `output_urls_limit` 已有显式覆盖，实际以 `output_urls_limit` 为准 |
| `update_time_position` | top | top | 更新时间位置 `top` / `bottom`；需 `open_update_time=True` |
| `language` | zh_CN | zh_CN | `zh_CN`/`en`，影响日志/M3U/错误消息本地化 |

### 3.2 调度、服务、路径与网络

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `update_mode` | interval | interval | `interval` 按间隔，`time` 按 `update_times` |
| `update_interval` | 12 | 12 | 间隔小时；空/0 且 `update_times` 空时不进入循环调度 |
| `update_times` | 空 | 空 | `HH:MM[,HH:MM...]`；仅 `update_mode=time` 且非空时生效 |
| `update_startup` | True | True | 启动后立即跑一次完整更新；当前重启容器会触发约 14 分钟全量更新 |
| `time_zone` | Asia/Shanghai | Asia/Shanghai | 调度和更新时间显示时区 |
| `source_file` | config/demo.txt | **config/user_demo.txt** | 频道模板（分类 + 频道名） |
| `final_file` | output/result.txt | output/result.txt | 主结果 txt；M3U 等由它派生 |
| `open_realtime_write` | True | True | 测速期间每 10s/防抖 2s/至少 25 条有效结果后原子刷新结果文件 |
| `open_service` | True | True | 桌面端页面提示开关；容器入口固定启 Nginx/Gunicorn，未真正用它停服务 |
| `service_port` | 8080 | 8080 | 对外 HTTP（Nginx）端口；环境变量 `PUBLIC_PORT=28000` 只影响生成 URL |
| `public_url` | 空 | **http://home.lan:28000**（env） | 生成 M3U/EPG/logo 的公共基址 |
| `app_port` | 5180 | 5180 | Flask 内部端口，Nginx 反代到此 |
| `public_scheme` | http | http | `public_url` 为空时的旧式公网协议 |
| `public_domain` | 127.0.0.1 | **home.lan**（env） | `public_url` 为空时使用的 Host |
| `cdn_url` | 空 | 空 | 订阅/EPG/台标的 CDN 前缀候选列表；当前未配置 |
| `http_proxy` | 空 | 空 | 订阅/EPG 请求代理 |

### 3.3 数据源与历史

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `open_local` | True | True | 启用 `config/local.txt` 与 `config/local/` 的本地源 |
| `open_subscribe` | True | True | 启用 `user_subscribe.txt`（覆盖 `subscribe.txt`）订阅源 |
| `open_auto_disable_source` | False | False | 请求失败/空内容/无匹配时自动在其文件中将 URL 前加 `#`；当前关闭 |
| `open_history` | True | **False** | 是否加载并保存 `output/data/cache.gz` 历史候选；当前关闭以避免旧源回流 |
| `open_headers` | True | True | 是否解析并透传 M3U/订阅请求头（User-Agent/Referer/Origin） |
| `user_agent` | 空 | 空 | 全局请求 UA；优先级：接口自带 > 订阅地址 UA > 全局 UA > 内置默认 |

### 3.4 测速、过滤与排序

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `open_speed_test` | True | True | 旧开关；当 `speed_test_mode` 有显式值时以模式为准 |
| `speed_test_mode` | quick | **full** | `quick` 达到目标有效数后跳过剩余；`full` 全测；`manual` 只收集不测速 |
| `open_stream_screenshot` | False | False | 是否对高速度候选额外 ffmpeg 截图并写 DB |
| `stream_screenshot_timeout` | 5 | 5 | 单次截图超时秒 |
| `stream_screenshot_width` | 640 | 640 | 截图最大宽 |
| `open_filter_resolution` | True | True | 启用 `min_resolution`/`max_resolution` 像素面积过滤；需要 ffmpeg/探测 |
| `open_filter_speed` | True | True | 启用最低速度/分辨率映射过滤 |
| `open_filter_ad` | True | True | 对 HLS 广告/无信号/短循环清单做过滤 |
| `open_full_speed_test` | False | False | 3.1.0 兼容开关；`speed_test_mode=full` 已使全测开启 |
| `speed_test_target` | 0 | 0 | quick 目标数；0 表示跟随 `output_urls_limit`（5） |
| `quick_test_target` | 0 | 0 | `speed_test_target` 的可读别名，非 0 优先 |
| `open_supply` | False | False | 补给模式：不因归属地/运营商/过滤阈值丢弃可测源；当前关闭 |
| `sort_by` | speed | **speed,delay** | 每频道候选排序维度，逗号分隔；speed 高优先、delay 低优先、resolution 高优先 |
| `min_resolution` | 1280x720 | 1280x720 | 最小分辨率；按宽×高像素数比较 |
| `max_resolution` | 3840x2160 | 3840x2160 | 最大分辨率 |
| `min_speed` | 0.5 | **0.7** | 最低速率，单位 MiB/s；没有映射时使用 |
| `resolution_speed_map` | 1280x720:0.2,1920x1080:0.5,3840x2160:1.0 | **1280x720:0.6,1920x1080:0.9,3840x2160:1.5** | 按 `resolution:speed` 的逐分辨率最低速率（MiB/s） |
| `performance_mode` | auto | auto | `auto` / `powersave` / `balance` / `fast`；当前容器实测解析为 fast（12 CPU、31.1 GiB，HTTP 16/probe 4/fetch 16） |
| `speed_test_limit` | 0 | 0 | 0 自动；>0 仅覆盖测速网络并发 |
| `speed_test_timeout` | 10 | 10 | 单候选总超时秒（HLS 分片内部又有 2s/4MiB 采样上限） |
| `speed_test_filter_host` | False | False | true 按 host 复用测速缓存，快但可能误判不同路径 |
| `request_timeout` | 10 | **120** | 订阅/EPG/查询请求超时秒；EPG 整源总超时额外取 `max(60, request_timeout*6)` |

### 3.5 协议、归属地、来源偏好与历史配额

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `ipv6_support` | False | **True** | 强制认为支持 IPv6，跳过在线检测 |
| `ipv_type` | all | all | 输出允许的协议：`ipv4` / `ipv6` / `all` |
| `ipv_type_prefer` | auto | auto | 非空时按列出的协议分桶并优先/过滤；`auto` 在支持 IPv6 时先 `ipv6` 后 `ipv4` |
| `location` | 空 | 空 | 归属地关键字过滤，逗号分隔；空为不限 |
| `isp` | 空 | 空 | 运营商关键字过滤，逗号分隔；空为不限 |
| `origin_type_prefer` | 空 | 空 | 非空时按列出的来源分桶，未列出的非白名单/HLS 来源会被丢弃；空时按测速顺序 |
| `local_num` | 10 | 10 | 3.1.0 容器主流程未实际用于限流/排序（仅保留配置属性） |
| `subscribe_num` | 10 | 10 | 同上 |

### 3.6 台标与 RTMP 中转

| key | config.ini 默认 | 当前生效 | 含义/备注 |
|---|---:|---:|---|
| `logo_url` | `https://www.xn--rgv465a.top/tvlogo` | **http://home.lan:28000/logo** | 非订阅台标回退基址；当前指向本地 `/logo` |
| `logo_type` | png | png | 台标扩展名 `png` / `jpg` / `jpeg` |
| `open_subscribe_logo` | True | **False** | 当前不优先使用订阅 `tvg-logo`，统一回退本地/配置台标 |
| `open_rtmp` | True | True | HLS 中转总开关；Linux 容器下 Nginx RTMP 已由 entrypoint 常驻 |
| `nginx_http_port` | 8080 | 8080 | 旧版 HTTP 端口别名；当前由 `service_port` 生效 |
| `nginx_rtmp_port` | 1935 | 1935 | RTMP 监听端口（仅容器内，不发布宿主） |
| `rtmp_idle_timeout` | 300 | **60** | HLS 流最后访问超过该秒数后停止 ffmpeg；监控线程每 5s 检查 |
| `rtmp_max_streams` | 10 | **20** | 同时 active + starting 的最大流数；满时返回 409，不主动淘汰旧流 |
| `rtmp_transcode_mode` | copy | **auto** | `copy` 仅尝试视频 copy；`auto` 按 fps/codec/UA 选择 copy 或 QSV/软编 |

> `local_num`/`subscribe_num` 的说明来自对 `utils/config.py` 与更新主流程的实际调用检索：3.1.0 容器主流程没有使用 `source_limits`。保留它们是为了配置兼容。

## 4. 更新流程细节

### 4.1 调度

- `main.py` 启动 `UpdateSource.start()`；若 `open_update=False` 直接退出本次更新（`main.py:872-891`）。
- 当前 `update_interval=12`，所以进入 `scheduler()`；`update_startup=True` 时先执行一次 `main()`（`main.py:915-925`）。
- 间隔模式下一轮时间 = 上一轮 `main()` 结束后当前时刻 + 12 小时；不是固定整点（`main.py:953-966`）。
- 时间模式：解析 `update_times` 为 `HH:MM`，对今天每个时间点若已过则加一天，取最早者等待（`main.py:929-952`）。
- `update_interval`/`update_times` 都为空或 0 时不进入调度循环，仅按 `update_startup` 跑一次。
- `open_update_time` 只控制结果文本里是否写更新时间，和调度器无关。

### 4.2 主流程

1. `start_run` 创建 `channel_results.db` run，写 `run_state.json` 为 `running`（`main.py:598-603`）。
2. `_prepare_channel_data`：重载 `alias.txt`，读取 `whitelist.txt`、`blacklist.txt`，从 `source_file`/`local`/`hls_data`/历史构建频道目录（`main.py:152-175`；`channel.py:309-418`）。
3. 自动检测 IPv6（当前被 `ipv6_support=True` 短路），并发抓取订阅与 EPG（当前 `open_subscribe_epg=False`，二者并发；`main.py:243-356`）。
4. EPG 成功后写 `output/epg/epg.xml` 与 `.gz`（`main.py:358-362`）。
5. 聚合：模板中的频道顺序、本地源、白名单、HLS 已有结果与订阅结果合并、去重、黑名单/冻结/协议/归属地过滤（`channel.py:681-797`）。
6. 启动 `ResultAggregator`，按 `speed_test_mode` 运行 `test_speed`；`manual` 模式不测速（`main.py:662-725`）。
7. 测速结果实时/最终排序写 `result.txt`、`result.m3u`、`ipv4|ipv6`、`hls.txt/m3u`，并同步 SQLite 快照/RTMP 映射（`aggregator.py:137-274`；`channel.py:1454-1527`）。
8. 若 `open_history=True` 才写 `cache.gz`/`frozen.gz`；当前 false，不保存历史（`main.py:747-749`）。
9. 写 `run_state.json` 为 `completed`/`completed_empty`/`failed`/`cancelled`（`main.py:825-836`）。

### 4.3 订阅抓取与频道匹配

- 订阅列表由 `user_subscribe.txt` 覆盖 `subscribe.txt`；每行一个 URL，可选 `UA="..."`/`User-Agent=...` 等 key=value（`tools.py:1271-1336`）。
- `[WHITELIST]` section 中的订阅源 URL 被标记为白名单来源；当前 `user_subscribe.txt` 10 个源均不在该 section。
- 并发最多 `performance.fetch_workers`（当前 fast=16）抓取，失败/空/无匹配可按 `open_auto_disable_source` 自动注释（当前关闭；`updates/subscribe/request.py:118-264`）。
- 内容以 `#EXTM3U` 判断 M3U，否则 TXT；M3U/TXT 解析后只保留在模板规范化频道名集合中的频道（`request.py:198-241`）。
- 频道名规范化 `format_channel_name`：先 `alias.get_primary`，再 `format_name`（OpenCC 繁体转简体、移除 `sub_pattern` 中的空格/连字符/括号/“频道/高清/HD/超清”等、`plus`→`+`、转小写；`alias.py:8-63`；`tools.py:667-675`；`constants.py:96-103`）。
- `alias.txt` 每行 `主名,别名1,别名2,...`；别名可为 `re:<regex>`，按文件顺序 `search` 匹配（`alias.py:18-38,56-63`）。
- 当前 `user_demo.txt` 定义模板分类与频道名；订阅结果匹配的是模板的主名集合。`open_unmatch_category=True` 才会收集未匹配频道，且这些频道不测速、不受 `output_urls_limit` 限制。

### 4.4 白名单与黑名单语义

- `whitelist.txt`：
  - `[WHITELIST]`（默认 section，实际上所有非 `[KEYWORDS]` 行）格式 `频道,URL` 或全局 `URL`；
  - `[KEYWORDS]` 格式 `频道,关键字` 或全局关键字，使用 URL **子串**匹配（`utils/whitelist.py:23-115`）；
  - 匹配优先级：频道精确 > 全局精确 > 频道关键字 > 全局关键字；
  - 精确白名单条目会被预加载到频道的候选列表最前；`origin="whitelist"` 或 `"hls"` 不参加测速/过滤，保留在排序前部；
  - 但 `get_total_urls` 最终仍会按 `output_urls_limit` 截断，白名单条目也占名额；当前 83 条白名单、50 个频道；
  - 本地源可用 URL 后缀 `$!` 标记白名单（`format_channel_data` 会剥离 `$` 并把 `!` 后的 origin 设为 whitelist；`channel.py:153-170`）。
- `blacklist.txt`：一行一个关键字，`get_urls_from_file(..., pattern_search=False)` 读取为非注释原文，`check_url_by_keywords` 做大小写敏感的**子串**匹配（`tools.py:327-334,832-850`）；订阅/本地源在进入候选池时被过滤，预加载的 whitelist/hls 特殊来源可绕过该检查。当前 74 条关键字。
- `open_history=True` 时 `cache.gz` 会合并上次候选；旧条目还要经过黑名单/冻结/过滤。当前 `open_history=False`，不会回流旧结果。
- 冻结机制：连续失败达到 3 次后按 `60s * 2^bad_count`（上限 24h）冻结 URL（`utils/frozen.py:7-60`）；当前 `open_history=False`，因此不会加载/保存 `frozen.gz`，但同进程内仍会记录本次失败。

### 4.5 测速与结果排序

`utils/speed.py` 和 `utils/channel.py` 的实际行为：

1. 候选去重：普通源按 `stable_result_id(url, headers)` 去重；`whitelist`/`hls` 不在测速集合中（`tools.py:580-610`；`channel.py:1122-1184`）。
2. `get_result` 先发 HEAD（超时 3s），跟随最多 5 次重定向；URL 中 `$` 后内容被截断（只测真实 URL）。
3. 若 `.m3u8` 或响应 Content-Type 为 HLS 类型：
   - 解析 master playlist，若有 variant 选择 `bandwidth` 最大者；
   - 用 variant 的 `resolution`/`frame_rate`（若有）；
   - 最多读 2 MiB playlist；广告过滤：URL/分片包含 `no_signal/advertisement/default_video/cctv_off/...` 或 `#EXT-X-ENDLIST` 且总时长 ≤90s 则丢弃（`speed.py:45-68,280-291,343-376`）；
   - 取末尾**前**两个完整分片（切片 `[-3:-1]`，排除可能仍在写入的最后一个分片；不足两个时回退取末尾最多 2 个）测速。
4. 单分片/直链下载 `get_speed_with_download`：
   - TTFB `delay`（毫秒）；
   - 64 KiB 流式块，速度单位 MiB/s；
   - 稳定窗口 4 个样本（跨度 <12%）且至少 1s/64KiB 可提前结束；
   - 每请求最多 4 MiB 或 2s（总候选仍受 `speed_test_timeout=10s` 的 `asyncio.timeout`）（`speed.py:133-211,383-405`）。
5. 无分辨率且速度达到 `min(min_speed, resolution_speed_map.values())` 时用 `ffprobe`/ffmpeg 取分辨率、fps、视频/音频 codec（`speed.py:410-429`）。
6. 过滤（`utils/channel_quality.py:9-75`）：
   - 必须 `speed > 0`、`delay >= 0` 且有限；
   - `open_supply=False` 时，速度 < `resolution_speed_map[resolution]`（无映射用 `min_speed`）→ `filtered_speed`；
   - 分辨率非空且 `open_filter_resolution=True` 时像素宽×高必须在 `min_resolution`～`max_resolution` 内，否则 `filtered_resolution`。
7. `speed_test_mode`：`full` 测完所有非特殊源；`quick` 每频道达到目标有效数后跳过后续；`manual` 仅采集候选。
8. 排序 `sort_channel_result`：`whitelist`/`hls` 保持原顺序置前；其余通过过滤的有效结果按 `sort_by` 逐维比较（当前 `speed` 降序，其次 `delay` 升序）；再按 `stable_result_id` 去重（`channel.py:1122-1184`；`speed.py:697-743`）。
9. 最终输出还受 `ipv_type_prefer` 与 `origin_type_prefer` 在 `get_total_urls` 中分桶影响（`tools.py:204-286`）：当前 `auto` 在 IPv6 支持开启时优先 IPv6，再 IPv4；空 `origin_type_prefer` 不按来源重排。`output_urls_limit=5` 最终截断。
10. IPv6：`ipv6_support=True` 跳过检测；`ipv_type=all` 允许双栈；inspection/cache 中 IPv6 结果有默认 `delay=0.1s`、`speed=inf` 的回退分支（`speed.py:37-43,645-647,712-715`）。

### 4.6 结果与日志文件格式

| 文件 | 格式 |
|---|---|
| `output/result.txt` | UTF-8；分类行 `分类,#genre#`；条目行 `频道,URL`；空行分隔分类；`open_update_time=True` 时会插入 `更新时间,#genre#` 与 `YYYY-MM-DD HH:MM:SS,URL`；当前关闭更新时间；普通频道最多 5 条，未匹配分类不限并直接写 `url` 占位（`channel.py:1276-1432`） |
| `output/result.m3u` | 由 result.txt 转换（`tools.py:459-530`）：首行 `#EXTM3U x-tvg-url="http://home.lan:28000/epg/epg.gz"`；每个条目 `#EXTINF:-1 tvg-id="主名" tvg-name="规范化名" tvg-logo="..." group-title="..."，原频道名`；可选 `#EXTVLCOPT:http-...` 透传请求头；下一行 URL；`tvg-id` 取别名主名，EPG 也使用该主名 |
| `output/hls.txt`、`output/hls.m3u` | 与 result 同结构；URL 替换为 `http://home.lan:28000/hls/<result_id>.m3u8`；仅 `open_rtmp`/`rtmp_available` 且本地服务时生成（`channel.py:1454-1527`） |
| `output/ipv4/`、`output/ipv6/` | 同 result/hls 结构，按 `ipv4`/`ipv6` 过滤；当前 `ipv4` 约 147 行、`ipv6` 约 96 行 |
| `output/log/result.jsonl`（没有根目录 `output/result.jsonl`） | 本次更新每条有效测速一条 JSON，`event="speed_test.valid_result"`，含 `run_id, category, id, name, url, origin, origin_name, ipv_type, location, isp, delay_ms, speed_mib_s, resolution, fps, video_codec, audio_codec, status, valid` 等；最多 10000 条 |
| `output/log/speed_test.jsonl` / `.log` | 所有测过的候选（含失败），字段结构同上，失败状态 `unreachable/timeout/filtered_speed/filtered_resolution/...` |
| `output/log/statistic.jsonl` | 每频道统计：`event="channel.statistic"`, `tested`, `valid`, `valid_percent`, `ipv4`, `ipv6`, `min_delay_ms`, `max_speed_mib_s`, `avg_valid_speed_mib_s`, `max_resolution`, `avg_fps`, 常见 codec（`channel.py:1187-1270`） |
| `output/log/statistic.log` | 上述统计的中文文本行；当前 `open_full_speed_test=False` 时文本格式不显示 tested/valid_percent 两个字段（JSON 仍有） |
| `output/log/unmatch.log/jsonl` | 订阅频道名不在模板中的未匹配记录（受 10000 上限） |
| `output/log/runtime.jsonl`、`output/log/log.log` | 运行事件与总日志；`output/log/subscribe/<sanitized_url>.txt` 保存抓到的订阅原文 |
| `output/data/run_state.json` | `{status, run_id, updated_at}`，status 可为 `completed` / `running` / `completed_empty` / `failed` / `cancelled` |
| `output/data/cache.gz`、`frozen.gz` | Python `pickle` + gzip（仅 `open_history=True` 时写），Rust 直接读取成本高，需迁移或忽略 |
| `output/data/channel_results.db`、`rtmp.db` | SQLite；当前 `channel_results.db` 约 523MB，`rtmp.db` 约 61KB；`result_data` 表按 source ID 存 URL/headers/codec/resolution/fps 供 `hls_proxy` 查询 |

### 4.7 频道/结果 ID 算法（必须复现）

#### 4.7.1 `/hls/<id>.m3u8` 的 ID：`stable_result_id`

上游实现位于 `NAS:/iptv-api/utils/identity.py:5-17`：

```python
headers = {
    str(k).strip().lower(): str(v).strip()
    for k, v in sorted((headers or {}).items(), key=lambda kv: str(kv[0]).lower())
    if v is not None
}
payload = json.dumps({"url": (url or "").strip(), "headers": headers},
                     ensure_ascii=False, sort_keys=True, separators=(",", ":"))
id = sha256(payload.encode("utf-8")).hexdigest()[:24]
```

- 输入 URL 是去除 `$extra_info` 后、对非特殊来源再经 `get_channel_url` 正则提取得到的 `normalized_url`（`channel.py:518-528`）；
- 空 headers 时 payload 精确为 `{"headers":{},"url":"<url>"}`，键序由 `sort_keys=True` 固定；
- 当前实测验证（空 headers）：
  - `http://122.136.195.178:8085/hls/1/index.m3u8` → `2db641b54bb7f1bef9abc43f`；
  - `http://218.104.239.114:9901/tsfile/live/0001_1.m3u8?key=txiptv&playlive=1&authid=0` → `db67217cdcb6ca70baade04e`；
  - `https://shangyan-livod-cdn.cmsrict.com/gitv_live/G_CCTV-1-HQ/G_CCTV-1-HQ.m3u8` → `08c98505e72cc5d944d93aa5`；
- 该 ID 是**候选 URL 的身份**，不是频道 ID；同一频道有多个 ID。Rust 必须按 Python `json.dumps` 规则做字节级规范化（不要直接依赖默认 `serde_json` 输出而跳过测试）；建议为所有 header /key/Unicode 情况建立 differential test。
- `output/hls.txt` 的 URL 由 `process_write_content` 拼成 `"{public_url}/hls/{item['id']}.m3u8"`（`channel.py:1330-1332`），所以复现此算法直接影响 TV 缓存 URL、`rtmp.db` 查询以及 `/hls_proxy`。

#### 4.7.2 内部频道 ID 与 EPG ID

- `stable_channel_id(category, name)` 已存在于 `identity.py:20-22`：`sha256(f"{category.strip()}\x1f{name.strip()}")[:24]`；3.1.0 主要用于 SQLite 频道 key，不是当前 HLS URL。
- M3U `tvg-id` 与 EPG `<channel id>` 使用 `channel_alias.get_primary(name)`（别名主名；`tools.py:447-456,493`，`epg/tools.py:18-24`），不是 SHA ID。因此 Rust 保留别名/规范化表即可保持 EPG 对齐；不要把 HLS 的 `stable_result_id` 当成 EPG ID。

### 4.8 HLS 中转现状（patch/rtmp.py + app.py + nginx）

| 环节 | 当前行为 | 证据 |
|---|---|---|
| Nginx RTMP | `worker_processes 1`；RTMP `1935`；application `hls`：`live on`, `hls on`, `hls_path /tmp/hls`, `hls_fragment 3s`, `hls_playlist_length 60`, `on_done http://127.0.0.1:5180/on_done` | `NAS:/etc/nginx/nginx.conf.template:1-24` |
| Gunicorn | `--worker-class gthread --threads 8 --workers=1 --timeout=1000`；单 worker 的 HTTP 线程共享一个 Python 进程 | `patch/entrypoint.sh:40`；当前 `ps` |
| 最大流/并发 | `MAX_STREAMS = config.rtmp_max_streams`（当前 20），按 active + starting 预留；满时 409，不淘汰旧流；`cleanup_streams` 存在但未被调用 | `patch/rtmp.py:43-46,99-140,603-619` |
| ffmpeg 输入 | `-loglevel error -re`；本地文件 `-stream_loop -1`；可选 `-headers`；`-map 0:v:0? -map 0:a:0?` | `patch/rtmp.py:436-474` |
| copy 策略 | 视频 `-c:v copy -bsf:v dump_extra`；音频始终 `-c:a aac -b:a 128k -ac 2`；输出 FLV 到 `rtmp://127.0.0.1:1935/hls/<id>` | `patch/rtmp.py:473-479` |
| auto/转码策略 | `auto`：fps >30 或硬编码 ID 强制视频转码；浏览器 UA 且 HEVC/AV1 也强制转码；其他 H.264 先试 copy 3s；失败后依次 `h264_qsv` → `h264_nvenc` → `h264_amf` → `libx264`（每个观察 3s）；模式在流启动时确定，后续复用该流的客户端 UA 不再生效 | `patch/rtmp.py:407-435,502-588` |
| 编码参数 | 转码统一 `-c:a aac -b:a 128k -ac 2`、`-force_key_frames expr:gte(t,n_forced*2)`；QSV 额外 `-g 50 -bf 0 -forced_idr 1`；libx264 `-preset veryfast -tune zerolatency` | `patch/rtmp.py:238-317,473-588` |
| 首播等待 | `hls_proxy` 轮询 `/tmp/hls/<id>.m3u8` 每 0.5s，最多 30s；要求 `#EXTINF` ≥2 且末尾不是 `#EXT-X-DISCONTINUITY` 才返回；超时后若 m3u8 已存在仍返回它 | `patch/app.py:480-545` |
| idle | `HLS_IDLE_TIMEOUT=config.rtmp_idle_timeout`（当前 60s）；监控线程每 5s 检查 `last_access`，仅成功读取 m3u8 才刷新；TS 直连不刷新；停止对应 ffmpeg | `patch/rtmp.py:633-652`；`patch/app.py:541-544` |
| 元数据 | `rtmp.db` 的 `result_data` 按 ID 存 URL/headers/video_codec/audio_codec/resolution/fps；auto 且 codec 缺失时用 `probe_url_sync` 补探 | `patch/rtmp.py:183-220,397-405`；`channel.py:1515-1517` |
| 无缓冲/真实问题 | `-re` 直接实时拉源、无 hold-back；上游停多久本地就停多久；`-force_key_frames` 修过 GOP 但首播仍受启动+2 分片等待；Gunicorn 8 线程在多个起流请求上最多阻塞 8 个 HTTP 线程 | `patch/rtmp.py:440-474`；`patch/app.py:496-545`；`chat` 2026-12-29 故障定位 |

### 4.9 EPG 与台标

- `epg.txt` 通过 `get_subscribe_entries` 读取，支持 `[WHITELIST]` 和可选 headers；当前只有 `http://epg.51zmt.top:8000/e.xml.gz`（`config/epg.txt:4`）。
- 抓取限制：单源压缩下载 64 MiB、解压 256 MiB、programme 500000 条、最多 3 个订阅发现源；失败重试；内容 SHA-256 去重（`updates/epg/request.py:30-35,263-342,345-386`）。
- 解析：流式 XML（`EpgStreamParser`），频道显示名经 `format_channel_name`；当前 `include_unmatched=open_unmatch_category=False`，只保留模板频道；programme 仅保留 `[now-1d, now+14d]`，title 做繁转简；同频道同 `start/stop` 以来源优先级（白名单 > 配置 > 发现）去重（`request.py:53-156,233-260,455-500`）。
- 输出：按规范化频道名输出 `output/epg/epg.xml`，再由 `tools.compress_to_gz` 写 `epg.gz`；`/epg/epg.xml`/`/epg/epg.gz` 访问时会再用 `_build_epg_with_icons()` 补 `<icon>`（`app.py:319-425`；`epg/tools.py:12-36`）。
- 台标本地文件：当前 `config/logo/` 65 个 PNG，文件名为频道主名；上游没有自动下载刷新器，需人工/脚本投放。生成 M3U 时 `open_subscribe_logo=False` 使每个条目用 `logo_url/<频道名>.<logo_type>`；当前 `logo_url=http://home.lan:28000/logo`（`tools.py:436-444,502-506`；`user_config.ini:21-22`）。
- **注意**：`/m3u`、`/hls/m3u` 的 `rewrite_m3u_logo_urls` 会把 `tvg-logo` 强制覆写为 `https://live.fanmingming.cn/tv/<CCTV1.png等>`；`/epg/epg.xml|gz` 动态补图标也使用同一个 `public_logo_url`，而不是本地 `/logo`（`app.py:199-221,326-353`）。因此当前“本地 logo 文件存在”不等于电视端实际访问本地 `/logo`；Rust 应修正或至少提供兼容开关。

### 4.10 日志、实时写入与调度观察

- `ArtifactWriter` 每次更新以 `w` 打开 `.log`/`.jsonl`，按 10k 截断；`result.jsonl`/`statistic.jsonl`/`speed_test.jsonl` 均为最近一次运行结果，不是长期追加日志（除非外部轮转）。
- 实时写入：`ResultAggregator` 每 10s 唤醒、防抖 2s；有效结果累计达到 `max(25, output_urls_limit)` 才触发非强制刷新；结束 `stop(flush=True)` 强制最后一次完整写入（`main.py:387-410`；`aggregator.py:112-135,323-344,362-410`）。
- `run_state.json` 更新阶段：开始 `running`，结束 `completed`/`completed_empty`/`failed`/`cancelled`；结果/日志 HTTP 空响应依赖它（`main.py:598-601,797-835`）。
- 当前最近一次全量运行：EPG 约 21:53 完成，result 约 22:07 完成；按当前配置下一次间隔约为完成后 12 小时，不是固定每日整点。

## 5. 兼容性检查清单（Rust 验收基线）

- [ ] 端点：全部 2.1/2.2 中 GET/POST 路径、状态码、Content-Type、附件头、CORS 与 2.3 run_state JSON。
- [ ] 兼容输出：`result.txt`/`result.m3u`/`hls.txt`/`hls.m3u`/`ipv4`/`ipv6`/`epg.xml`/`epg.gz`/`logo/*` 的格式及原子替换。
- [ ] ID：`stable_result_id` 与现网 100% 一致（空 headers、大小写、重复 header、Unicode、query、`$` 后缀）；`stable_channel_id` 内部键一致。
- [ ] 频道名：OpenCC/别名/正则/大小写/繁简变化不会改变 `tvg-id` 与 EPG `<channel id>`。
- [ ] 配置：`config.ini` + `user_config.ini` 覆盖 + `PUBLIC_URL/PUBLIC_DOMAIN/PUBLIC_PORT` 环境覆盖；`user_` 文件优先；非法配置 fail fast 且不写生产。
- [ ] 源语义：`user_subscribe` 10 源、`whitelist` 83/50、`blacklist` 74 关键字、`open_history=False`、压缩/冻结规则与当前一致。
- [ ] 测速：HLS master/media、末尾前两片（不足回退）、4MiB/2s、10s 总超时、min_speed、resolution map、sort_by speed,delay、full/quick/manual、IPv6。
- [ ] 中转：copy+`dump_extra`、AAC 2ch、QSV/libx264 fallback、2s/3s GOP、首播分片门槛、60s idle、20 并发；不保留 Nginx RTMP 的独立端点需明确兼容策略。
- [ ] EPG：1d back/14d ahead、500k/64MiB/256MiB 限制、去重优先级、T2S、65 频道/4475 programme 量级。
- [ ] 运维：10k 截断、`run_state`、日志可读、QSV 健康检查、并行 28001 验证。
