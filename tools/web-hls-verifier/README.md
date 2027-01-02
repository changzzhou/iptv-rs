# Gate A H5/HLS 独立播放验证页

这是一个**无需构建**的静态 H5 页面，用于 Gate A 的独立客户端验证：输入任意公开 HLS `m3u8` URL 后播放，并持续观察清单推进、discontinuity、重试与重连行为。它不读取生产服务的内部状态，不调用管理 API，不依赖 CDN，也不修改生产 Rust 服务。

> **定位与边界**：本页用于验证“某个浏览器能否播放公开 HLS URL，以及清单/重连行为是否可观察”。它不是真实电视、机顶盒或运营商 App 的验收替代品。真实电视的品牌、型号、系统、App 版本、解码器和网络条件仍需单独记录；在真实设备完成测试前，只能写“H5/自动化验证通过，真实电视未验证”。

## 文件

- `index.html`：静态页面结构。
- `app.js`：播放器封装、清单轮询、指标、重试/重连逻辑。
- `styles.css`：桌面与 1920×1080 电视可用的高对比度布局。
- `vendor/hls.min.js`：本地 vendored hls.js 1.7.5。
- `vendor/hls.js.LICENSE.txt`、`vendor/README.md`：版本、来源、许可证与哈希记录。
- `tests/run-tests.cjs`：Node 静态、语法与纯函数自检，无需 npm 依赖。

## 快速启动（无需构建）

在仓库根目录执行：

```sh
cd tools/web-hls-verifier
python3 -m http.server 8080
```

浏览器打开：

```text
http://127.0.0.1:8080/
```

`python3 -m http.server 8080` 默认监听所有本地接口，因此也可以从同一局域网的电视/另一台机器打开工作站 IP：

```text
http://<工作站局域网IP>:8080/
```

如果只想本机访问，可显式加 `--bind 127.0.0.1`。从电视访问时请确认工作站防火墙允许该端口；不要把含 token 的 HLS 地址放进页面 URL 或分享给无关设备。

注意：

- 建议通过 HTTP 提供本页，不要直接双击 `index.html` 用 `file://` 打开；某些浏览器的 CORS/fetch 行为在 `file://` 下不可靠。
- 如果本页通过 HTTPS 提供，而 HLS 地址是 `http://`，浏览器会按混合内容策略阻止请求。局域网验证请用 HTTP 提供本页，或把本页反向代理到 HTTPS。
- 页面是纯静态的，没有 npm build、没有 bundler、没有运行时网络安装。

## 测试 iptv-rs HLS 地址

1. 确保 `iptv-rs` 的公开 HLS 地址可从运行浏览器的机器访问，例如：
   `http://home.lan:28000/hls/<channel_id>.m3u8`。
2. 启动本页并打开 `http://127.0.0.1:8080/`（或局域网地址）。
3. 在“HLS m3u8 URL”输入框粘贴完整地址，点击“播放 / 连接”。
4. 观察“播放状态”“首帧耗时”“当前缓冲”“分辨率”“码率”和视频画面。
5. 至少等待 3 个清单轮询周期（每 2 秒一次，正常约 6 秒），确认：
   - “清单观测”从 `连续 1 次`、`连续 2 次` 进入 `连续 3 次` 后才显示“稳定观测”；
   - `MEDIA SEQUENCE` 随直播清单推进而变化，并显示最近一次变化的增量/回退；
   - `EXT-X-DISCONTINUITY` 显示当前窗口内数量、本次会话累计观察数量、最近标记对应的 media sequence 与时间；
   - 发生 503/429 时，错误区显示 HTTP 状态码、`Retry-After`（如服务器暴露）和下一次自动重试倒计时；
   - “断开”后停止播放与抓取，“重连”后重新建立播放器并累计重连次数。
6. 对同一地址在 Chrome/Edge/Firefox 和 Safari/iOS 上分别记录浏览器版本、时间、指标与结果；不要把含 token 的地址或截图放入提交记录。

### CORS 与 Retry-After 要求

页面通过浏览器 `fetch(..., { cache: "no-store", credentials: "omit" })` 抓取清单，hls.js 也通过浏览器请求清单和分片。跨域访问 HLS 服务时，服务端需要允许页面来源的 CORS，例如：

```http
Access-Control-Allow-Origin: *
```

如果目标是 `http://home.lan:28000`、页面是 `http://127.0.0.1:8080`，两者不同源，必须允许 CORS；否则页面会显示“清单抓取失败（网络错误或 CORS 被拒绝）”。

`Retry-After` 不是浏览器默认可读的 CORS 安全响应头。若要在跨域场景显示服务器返回的 `Retry-After`，HLS 服务还需要发送：

```http
Access-Control-Expose-Headers: Retry-After
```

如果服务端没有暴露该头，页面仍会显示 HTTP 状态码（如 `HTTP 503`），并把 `Retry-After` 显示为“未提供或跨域未暴露”，然后按指数退避自动重试。同源部署或正确暴露响应头时可直接读取并遵守 `Retry-After`。

## 支持的浏览器

| 浏览器 | 播放路径 | 说明 |
| --- | --- | --- |
| Chrome / Edge（桌面） | 本地 `vendor/hls.min.js` + MSE | 需要浏览器支持 MSE；不依赖 CDN |
| Firefox（桌面） | 本地 `vendor/hls.min.js` + MSE | 需要浏览器支持 MSE；不依赖 CDN |
| Safari / iOS Safari | 原生 HLS | 通过 `video.canPlayType` 走浏览器原生播放器 |
| iOS 上的 Chrome 等浏览器 | 原生 HLS | 受 iOS 平台限制，按原生 HLS 处理 |
| 其他支持原生 HLS 的浏览器 | 原生 HLS | 仅当没有可用 hls.js/MSE 时回退 |
| 不支持 MSE 且不支持原生 HLS 的浏览器 | 不支持 | 页面显示明确错误，不会假装播放成功 |

## 指标含义

- **播放状态**：未开始、连接中、缓冲中、播放中、已暂停、重载中、等待重试、重连中、已断开、已结束、错误或不支持。
- **首帧耗时**：从点击播放/重连/自动重连开始，到首个渲染帧的时间。支持 `requestVideoFrameCallback` 的浏览器使用该回调；否则用 `playing`/`timeupdate` 近似，因此不同浏览器不能直接做精确的帧级比较。
- **当前缓冲**：`video.currentTime` 所在连续 `buffered` 区间到区间末尾的秒数；若当前位置处于空隙则为 0。
- **分辨率**：优先显示 `video.videoWidth × video.videoHeight`（浏览器实际输出），否则显示 hls.js 当前档位或清单声明的分辨率。
- **码率**：来自 hls.js 当前档位、`EXT-X-BITRATE` 或主清单唯一档位的**声明值**，不是实际网络吞吐测量；多档主清单在原生模式下通常显示 `—`。
- **HLS media sequence**：周期性 `fetch`（`cache: "no-store"`）解析 `#EXT-X-MEDIA-SEQUENCE`。输入主清单时，Safari 原生模式无法直接读取子清单的 media sequence；hls.js 模式会读取 hls.js 已加载子清单的原始清单文本。
- **EXT-X-DISCONTINUITY**：显示最新清单窗口内标记数、本次会话按 media sequence 去重后的累计观察数、最近一次新标记对应的 sequence/时间，以及 `#EXT-X-DISCONTINUITY-SEQUENCE`（如有）。滑动窗口会让标记移出窗口，因此“窗口”与“累计”可能不同。
- **重连次数**：自动重试触发的重建播放器和用户手动点击“重连”的次数累计；点击“断开”后的重连也会计入。
- **清单观测**：每次轮询都使用 `fetch(..., { cache: "no-store" })`。**一次 HTTP 200 不会标记为稳定**；至少连续 3 次有效清单 200 后才显示“稳定观测”。清单无效、网络失败或非 2xx 会重置连续计数。
- **最近错误**：显示最近一次输入/清单/播放器/原生播放错误的脱敏信息；恢复后保留“最近错误（已恢复）”，不会显示含 token 的 URL。

## 重试与重连行为

- `429`、`503`、其他 `5xx`、网络错误、请求超时（8 秒）以及无效的 HTTP 200 清单：按指数退避自动重试，序列为 1s、2s、4s、8s、16s，最大 30s。
- `429`/`503`：如果响应头 `Retry-After` 可读，页面显示原始值及解析结果（delta-seconds 或 HTTP-date），并使用 `max(指数退避, Retry-After)` 作为下一次延迟；最大按 24 小时封顶。
- `404`、`410` 和其他 `4xx`：显示状态码并停止自动轮询，需手动“重载清单”或“重连”。
- hls.js 内部会做有限次清单/分片重试；致命错误后页面按上述退避重建播放器，并累计“重连次数”。原生 HLS 的网络/加载错误也走页面级重连。
- “暂停”只暂停播放，不停止清单观测；“断开”停止播放、清单轮询和重连定时器；“重载清单”立即重新抓取一次并重新开始连续 200 观测；“重连”重建播放器并重新开始观测。

## 隐私与 token 处理

- 输入 URL 只保存在当前页面的输入框和内存变量中；不写入 `localStorage`、`sessionStorage`、IndexedDB、cookie 或 URL hash/query。
- 页面不加载第三方脚本、字体、图片、分析或遥测；所有页面资源均为同目录本地文件。
- 页面不调用 `console` 输出 URL；hls.js 以 `debug: false` 构造，避免其把请求 URL 写入控制台。
- 页面只请求用户输入的 HLS URL，以及该 HLS 清单自身引用的子清单/分片/密钥等播放资源；不请求生产服务内部 API、管理端点或第三方服务。
- 浏览器开发者工具的网络面板、浏览器历史/自动填充提示、服务器访问日志仍可能看到完整 URL/token；这是网络请求本身的可见性，本页无法隐藏。不要把含 token 的地址放进本页 URL、书签、提交记录或公开截图。

## 已知限制

- **不能替代真实电视验收**：H5 测试通过不代表电视/机顶盒/运营商 App 能解码、能处理 720p/1080p、25/30fps、码率、音频、DRM、TLS 证书或双栈网络。
- **CORS/混合内容**：跨域清单和分片需要服务端允许 CORS；HTTPS 页面不能请求 HTTP HLS。
- **Retry-After 可见性**：跨域时服务端必须 `Access-Control-Expose-Headers: Retry-After`；否则只能显示状态码并按退避重试。
- **Safari 原生主清单限制**：原生 HLS 不提供已选子清单的原始文本，因此主清单输入时 media sequence/discontinuity 可能无法显示；直接输入媒体清单（iptv-rs 的 `/hls/<channel_id>.m3u8` 就是媒体清单）可以观察。hls.js 模式可通过已加载子清单补齐。
- **不验证 TS 内部结构**：本页不做 PAT/PMT、IDR、SPS/PPS、PTS/DTS、截断或解码 smoke 校验；这些需要独立 TS validator/ffprobe/真实解码流程。
- **码率不是实测吞吐**：显示的是清单/档位声明值；带宽、丢包、TTFB、吞吐需要另外的测量。
- **首帧精度受浏览器影响**：`requestVideoFrameCallback` 与 `playing`/`timeupdate` 回退的语义不同；自动重连时的首帧也受浏览器自动播放策略影响。
- **加密/DRM**：普通 AES-128 HLS 可交由 hls.js 处理；DRM/Key Systems 未做专门验证或配置。
- **浏览器自动播放策略**：自动重连可能因没有用户手势而被浏览器阻止，此时状态显示“已暂停”，点击“播放 / 连接”即可继续。
- **VOD/静态清单**：VOD 的 media sequence 可能不推进；页面只以连续有效 200 判断清单观测稳定，不把“sequence 未变”误报为失败。
- **服务端会看到额外清单请求**：页面自己的 `fetch no-store` 周期观测与 hls.js 内部清单加载是并行的，因此同一 URL 可能看到比播放器本身更多的清单请求；这是独立观测所需。
- **不覆盖多路压力、生产内部状态或真实电视矩阵**：这些属于 Gate A/B 其他验证工作。

## 自检

在 `tools/web-hls-verifier` 目录执行：

```sh
node --check app.js
node tests/run-tests.cjs
```

`tests/run-tests.cjs` 检查：

- URL 校验不改变 token，且错误信息不回显输入值；
- 媒体清单/主清单解析、media sequence、discontinuity 计数与跨窗口去重；
- `Retry-After`（秒数和 HTTP-date）解析、退避计算、缓冲区计算、格式化；
- 连续 1/2 次 200 不会标为稳定，至少 3 次才稳定；
- 页面只引用本地静态资源，`app.js` 不含控制台输出、浏览器持久化或遥测；
- vendored hls.js 版本为 `1.7.5`，许可证与来源记录存在；
- README 包含启动方式、浏览器支持、CORS/Retry-After 与限制说明。

如果本机有 Node，可直接运行以上命令；如果有 Chrome/Playwright，可在自检之外做一次真实浏览器冒烟，并把结果写入 Gate A 验证记录。

## 许可证

- 本工具页面源码随仓库许可证管理。
- vendored `hls.js` 1.7.5 采用 Apache-2.0，详见 `vendor/hls.js.LICENSE.txt` 与 `vendor/README.md`。
