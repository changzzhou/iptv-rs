(function hlsVerifier(global) {
  'use strict';

  var MANIFEST_POLL_INTERVAL_MS = 2000;
  var MANIFEST_FETCH_TIMEOUT_MS = 8000;
  var STABLE_MANIFEST_SUCCESSES = 3;
  var RETRY_BASE_MS = 1000;
  var RETRY_MAX_BACKOFF_MS = 30000;
  var MAX_RETRY_AFTER_MS = 24 * 60 * 60 * 1000;
  var FIRST_FRAME_FALLBACK_MS = 500;

  function parseNonNegativeInt(value) {
    var text = String(value == null ? '' : value).trim();
    if (!/^\d+$/.test(text)) {
      return null;
    }
    var number = Number(text);
    return Number.isSafeInteger(number) ? number : null;
  }

  function parseNonNegativeNumber(value) {
    var text = String(value == null ? '' : value).trim();
    if (!text) {
      return null;
    }
    var number = Number(text);
    return Number.isFinite(number) && number >= 0 ? number : null;
  }

  function validateStreamUrl(rawValue) {
    var raw = String(rawValue == null ? '' : rawValue).trim();
    if (!raw) {
      return { ok: false, error: '请输入 HLS m3u8 地址。' };
    }
    var parsed;
    try {
      parsed = new URL(raw);
    } catch (_) {
      return { ok: false, error: 'URL 格式无效；请输入以 http:// 或 https:// 开头的 HLS 地址。' };
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return { ok: false, error: '只允许 http:// 或 https:// 的 HLS 地址。' };
    }
    if (!parsed.hostname) {
      return { ok: false, error: 'URL 缺少主机名。' };
    }
    return { ok: true, url: raw };
  }

  function parseAttributeList(input) {
    var result = {};
    var text = String(input == null ? '' : input);
    var index = 0;
    while (index < text.length) {
      while (index < text.length && (text[index] === ',' || /\s/.test(text[index]))) {
        index += 1;
      }
      if (index >= text.length) {
        break;
      }
      var equals = text.indexOf('=', index);
      if (equals === -1) {
        break;
      }
      var key = text.slice(index, equals).trim();
      index = equals + 1;
      var value = '';
      if (text[index] === '"') {
        index += 1;
        var endQuote = index;
        while (endQuote < text.length && text[endQuote] !== '"') {
          endQuote += 1;
        }
        value = text.slice(index, endQuote);
        index = endQuote + 1;
      } else {
        var endComma = text.indexOf(',', index);
        if (endComma === -1) {
          endComma = text.length;
        }
        value = text.slice(index, endComma).trim();
        index = endComma;
      }
      if (key) {
        result[key] = value;
      }
      if (text[index] === ',') {
        index += 1;
      }
    }
    return result;
  }

  function parseResolution(value) {
    var match = /^(\d+)x(\d+)$/i.exec(String(value == null ? '' : value).trim());
    if (!match) {
      return null;
    }
    var width = Number(match[1]);
    var height = Number(match[2]);
    if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
      return null;
    }
    return { width: width, height: height };
  }

  function parseStreamInf(attributeText) {
    var attrs = parseAttributeList(attributeText);
    var bandwidth = parseNonNegativeNumber(attrs.BANDWIDTH);
    var averageBandwidth = parseNonNegativeNumber(attrs['AVERAGE-BANDWIDTH']);
    return {
      bandwidth: bandwidth,
      averageBandwidth: averageBandwidth,
      resolution: parseResolution(attrs.RESOLUTION),
      codecs: attrs.CODECS || null,
      uri: null
    };
  }

  function parseManifest(text) {
    if (typeof text !== 'string') {
      return { ok: false, error: '响应内容不是文本。' };
    }
    var normalized = text.replace(/^\uFEFF/, '').replace(/\r\n?/g, '\n');
    var lines = normalized.split('\n').map(function (line) {
      return line.trim();
    });
    if (lines.indexOf('#EXTM3U') === -1) {
      return { ok: false, error: '响应不是 HLS 清单（缺少 #EXTM3U）。' };
    }

    var mediaSequence = null;
    var discontinuitySequence = null;
    var targetDuration = null;
    var playlistType = null;
    var bitrateKbps = null;
    var endList = false;
    var hasStreamInf = false;
    var hasMasterTag = false;

    lines.forEach(function (line) {
      if (line === '#EXT-X-ENDLIST') {
        endList = true;
      } else if (line.indexOf('#EXT-X-STREAM-INF:') === 0) {
        hasStreamInf = true;
        hasMasterTag = true;
      } else if (line.indexOf('#EXT-X-I-FRAME-STREAM-INF:') === 0 || line.indexOf('#EXT-X-MEDIA:') === 0) {
        hasMasterTag = true;
      } else if (line.indexOf('#EXT-X-MEDIA-SEQUENCE:') === 0) {
        mediaSequence = parseNonNegativeInt(line.slice('#EXT-X-MEDIA-SEQUENCE:'.length));
      } else if (line.indexOf('#EXT-X-DISCONTINUITY-SEQUENCE:') === 0) {
        discontinuitySequence = parseNonNegativeInt(line.slice('#EXT-X-DISCONTINUITY-SEQUENCE:'.length));
      } else if (line.indexOf('#EXT-X-TARGETDURATION:') === 0) {
        targetDuration = parseNonNegativeNumber(line.slice('#EXT-X-TARGETDURATION:'.length));
      } else if (line.indexOf('#EXT-X-PLAYLIST-TYPE:') === 0) {
        playlistType = line.slice('#EXT-X-PLAYLIST-TYPE:'.length).trim() || null;
      } else if (line.indexOf('#EXT-X-BITRATE:') === 0) {
        bitrateKbps = parseNonNegativeNumber(line.slice('#EXT-X-BITRATE:'.length));
      }
    });

    var baseSequence = mediaSequence === null ? 0 : mediaSequence;
    var segmentIndex = 0;
    var pendingDuration = null;
    var pendingDiscontinuity = false;
    var pendingStreamInf = null;
    var waitingForVariantUri = false;
    var variants = [];
    var segments = [];
    var discontinuityCount = 0;
    var discontinuityMarkers = [];

    lines.forEach(function (line) {
      if (!line) {
        return;
      }
      if (line.indexOf('#EXT-X-STREAM-INF:') === 0) {
        pendingStreamInf = parseStreamInf(line.slice('#EXT-X-STREAM-INF:'.length));
        waitingForVariantUri = true;
        return;
      }
      if (waitingForVariantUri && line[0] !== '#') {
        if (pendingStreamInf) {
          pendingStreamInf.uri = line;
          variants.push(pendingStreamInf);
        }
        pendingStreamInf = null;
        waitingForVariantUri = false;
        return;
      }
      if (line === '#EXT-X-DISCONTINUITY') {
        discontinuityCount += 1;
        pendingDiscontinuity = true;
        discontinuityMarkers.push(baseSequence + segmentIndex);
        return;
      }
      if (line.indexOf('#EXTINF:') === 0) {
        var durationText = line.slice('#EXTINF:'.length).split(',')[0];
        pendingDuration = parseNonNegativeNumber(durationText);
        return;
      }
      if (line[0] === '#') {
        return;
      }
      if (!hasMasterTag) {
        segments.push({
          sequence: baseSequence + segmentIndex,
          duration: pendingDuration,
          discontinuity: pendingDiscontinuity,
          uri: line
        });
        segmentIndex += 1;
        pendingDuration = null;
        pendingDiscontinuity = false;
      }
    });

    var isMaster = hasMasterTag || hasStreamInf;
    var isMedia = !isMaster && (
      segments.length > 0 ||
      mediaSequence !== null ||
      targetDuration !== null ||
      discontinuityCount > 0
    );

    if (!isMaster && !isMedia) {
      return { ok: false, error: 'HLS 清单不含媒体分片或主清单档位。' };
    }

    var firstSequence = null;
    var lastSequence = null;
    if (segments.length > 0) {
      firstSequence = segments[0].sequence;
      lastSequence = segments[segments.length - 1].sequence;
    } else if (isMedia && mediaSequence !== null) {
      firstSequence = mediaSequence;
    }

    return {
      ok: true,
      isMaster: isMaster,
      isMedia: isMedia,
      mediaSequence: isMaster ? null : mediaSequence,
      discontinuitySequence: isMaster ? null : discontinuitySequence,
      discontinuityCount: isMaster ? 0 : discontinuityCount,
      discontinuityMarkers: isMaster ? [] : discontinuityMarkers,
      lastDiscontinuitySequence: isMaster || discontinuityMarkers.length === 0
        ? null
        : discontinuityMarkers[discontinuityMarkers.length - 1],
      targetDuration: targetDuration,
      playlistType: playlistType,
      bitrateKbps: isMaster ? null : bitrateKbps,
      endList: endList,
      segmentCount: segments.length,
      firstSequence: firstSequence,
      lastSequence: lastSequence,
      segments: segments,
      variants: variants
    };
  }

  function parseRetryAfter(headerValue, nowMs) {
    var now = Number.isFinite(nowMs) ? nowMs : Date.now();
    if (headerValue == null) {
      return { present: false, raw: null, delayMs: null, until: null, mode: 'missing' };
    }
    var raw = String(headerValue).replace(/[\u0000-\u001f\u007f]/g, ' ').trim();
    if (!raw) {
      return { present: false, raw: null, delayMs: null, until: null, mode: 'missing' };
    }
    if (/^\d+$/.test(raw)) {
      var seconds = Number(raw);
      if (!Number.isFinite(seconds)) {
        return { present: true, raw: raw.slice(0, 80), delayMs: null, until: null, mode: 'invalid' };
      }
      var delayMs = Math.min(seconds * 1000, MAX_RETRY_AFTER_MS);
      return {
        present: true,
        raw: raw.slice(0, 80),
        delayMs: delayMs,
        until: now + delayMs,
        mode: 'seconds'
      };
    }
    var dateMs = Date.parse(raw);
    if (Number.isFinite(dateMs)) {
      var dateDelayMs = Math.min(Math.max(0, dateMs - now), MAX_RETRY_AFTER_MS);
      return {
        present: true,
        raw: raw.slice(0, 80),
        delayMs: dateDelayMs,
        until: now + dateDelayMs,
        mode: 'http-date'
      };
    }
    return { present: true, raw: raw.slice(0, 80), delayMs: null, until: null, mode: 'invalid' };
  }

  function computeRetryDelayMs(attempt, retryAfterMs) {
    var n = Number.isFinite(attempt) && attempt > 0 ? Math.floor(attempt) : 1;
    var exponent = Math.min(n - 1, 10);
    var backoff = Math.min(RETRY_MAX_BACKOFF_MS, RETRY_BASE_MS * Math.pow(2, exponent));
    var serverDelay = Number.isFinite(retryAfterMs) && retryAfterMs > 0 ? retryAfterMs : 0;
    return Math.max(backoff, serverDelay);
  }

  function computeBufferedAhead(video) {
    if (!video || !video.buffered || typeof video.buffered.length !== 'number') {
      return 0;
    }
    var currentTime = Number.isFinite(video.currentTime) ? video.currentTime : 0;
    var length = video.buffered.length;
    for (var index = 0; index < length; index += 1) {
      var start = video.buffered.start(index);
      var end = video.buffered.end(index);
      if (currentTime >= start - 0.25 && currentTime <= end + 0.25) {
        return Math.max(0, end - currentTime);
      }
    }
    return 0;
  }

  function formatFirstFrame(ms) {
    if (!Number.isFinite(ms) || ms < 0) {
      return '—';
    }
    if (ms < 1000) {
      return Math.round(ms) + ' ms';
    }
    return (ms / 1000).toFixed(2) + ' s';
  }

  function formatBufferSeconds(seconds) {
    if (!Number.isFinite(seconds) || seconds < 0) {
      return '—';
    }
    return seconds.toFixed(1) + ' s';
  }

  function formatBitrate(bitsPerSecond) {
    if (!Number.isFinite(bitsPerSecond) || bitsPerSecond <= 0) {
      return '—';
    }
    if (bitsPerSecond >= 1000000) {
      return (bitsPerSecond / 1000000).toFixed(2) + ' Mbps';
    }
    if (bitsPerSecond >= 1000) {
      return Math.round(bitsPerSecond / 1000) + ' kbps';
    }
    return Math.round(bitsPerSecond) + ' bps';
  }

  function formatResolution(width, height) {
    if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
      return '—';
    }
    return Math.round(width) + '×' + Math.round(height);
  }

  function formatClock(timestampMs) {
    if (!Number.isFinite(timestampMs)) {
      return '—';
    }
    var date = new Date(timestampMs);
    return [date.getHours(), date.getMinutes(), date.getSeconds()].map(function (part) {
      return String(part).padStart(2, '0');
    }).join(':');
  }

  function statusLabelForCode(status) {
    if (status === 429) {
      return '请求过多';
    }
    if (status === 503) {
      return '服务暂不可用';
    }
    if (status === 404) {
      return '未找到';
    }
    if (status === 410) {
      return '已失效';
    }
    if (status >= 500) {
      return '服务端错误';
    }
    if (status >= 400) {
      return '请求错误';
    }
    return 'HTTP 响应';
  }

  function formatRetryAfterInfo(info) {
    if (!info || !info.present) {
      return '未提供或跨域未暴露';
    }
    if (info.mode === 'seconds' && Number.isFinite(info.delayMs)) {
      return info.raw + ' 秒（' + Math.round(info.delayMs) + ' ms）';
    }
    if (info.mode === 'http-date' && Number.isFinite(info.delayMs)) {
      return info.raw + '（约 ' + Math.ceil(info.delayMs / 1000) + ' 秒）';
    }
    return info.raw + '（无法解析，改用指数退避）';
  }

  function isManifestStable(consecutiveSuccesses) {
    return Number.isFinite(consecutiveSuccesses) && consecutiveSuccesses >= STABLE_MANIFEST_SUCCESSES;
  }

  function createDiscontinuityTracker() {
    return {
      seenKeys: new Set(),
      windowCount: 0,
      total: 0,
      lastMarker: null,
      lastDiscontinuitySequence: null
    };
  }

  function updateDiscontinuityTracker(tracker, parsed, nowMs) {
    if (!tracker || !parsed || !parsed.ok || !parsed.isMedia || parsed.isMaster) {
      return tracker;
    }
    tracker.windowCount = Number.isFinite(parsed.discontinuityCount) ? parsed.discontinuityCount : 0;
    if (Number.isFinite(parsed.discontinuitySequence)) {
      tracker.lastDiscontinuitySequence = parsed.discontinuitySequence;
    }
    var markers = Array.isArray(parsed.discontinuityMarkers) ? parsed.discontinuityMarkers : [];
    if (markers.length > 0 && markers.every(Number.isFinite)) {
      markers.forEach(function (sequence) {
        var key = 'seq:' + sequence;
        if (!tracker.seenKeys.has(key)) {
          tracker.seenKeys.add(key);
          tracker.total += 1;
        }
      });
      var latest = markers[markers.length - 1];
      if (!tracker.lastMarker || tracker.lastMarker.sequence !== latest) {
        tracker.lastMarker = {
          sequence: latest,
          observedAt: Number.isFinite(nowMs) ? nowMs : Date.now()
        };
      }
    } else if (markers.length > 0) {
      tracker.total = Math.max(tracker.total, tracker.windowCount);
      if (!tracker.lastMarker) {
        tracker.lastMarker = {
          sequence: null,
          observedAt: Number.isFinite(nowMs) ? nowMs : Date.now()
        };
      }
    }
    return tracker;
  }

  function readHeaderFromNetworkDetails(networkDetails, headerName) {
    if (!networkDetails) {
      return null;
    }
    try {
      if (networkDetails.headers && typeof networkDetails.headers.get === 'function') {
        return networkDetails.headers.get(headerName);
      }
      if (typeof networkDetails.getResponseHeader === 'function') {
        return networkDetails.getResponseHeader(headerName);
      }
    } catch (_) {
      return null;
    }
    return null;
  }

  var pureApi = {
    MANIFEST_POLL_INTERVAL_MS: MANIFEST_POLL_INTERVAL_MS,
    MANIFEST_FETCH_TIMEOUT_MS: MANIFEST_FETCH_TIMEOUT_MS,
    STABLE_MANIFEST_SUCCESSES: STABLE_MANIFEST_SUCCESSES,
    RETRY_BASE_MS: RETRY_BASE_MS,
    RETRY_MAX_BACKOFF_MS: RETRY_MAX_BACKOFF_MS,
    validateStreamUrl: validateStreamUrl,
    parseAttributeList: parseAttributeList,
    parseManifest: parseManifest,
    parseRetryAfter: parseRetryAfter,
    computeRetryDelayMs: computeRetryDelayMs,
    computeBufferedAhead: computeBufferedAhead,
    formatFirstFrame: formatFirstFrame,
    formatBufferSeconds: formatBufferSeconds,
    formatBitrate: formatBitrate,
    formatResolution: formatResolution,
    formatClock: formatClock,
    formatRetryAfterInfo: formatRetryAfterInfo,
    isManifestStable: isManifestStable,
    createDiscontinuityTracker: createDiscontinuityTracker,
    updateDiscontinuityTracker: updateDiscontinuityTracker,
    readHeaderFromNetworkDetails: readHeaderFromNetworkDetails,
    statusLabelForCode: statusLabelForCode
  };

  if (typeof module !== 'undefined' && module.exports) {
    module.exports = pureApi;
  }

  if (typeof document === 'undefined') {
    return;
  }

  var els = null;
  var runtime = null;
  var refreshTimer = null;

  function nowMs() {
    return global.performance && typeof global.performance.now === 'function'
      ? global.performance.now()
      : Date.now();
  }

  function createRuntime() {
    return {
      sessionUrl: null,
      lastUrl: null,
      active: false,
      sessionToken: 0,
      playerGeneration: 0,
      engine: null,
      hls: null,
      probeTimer: null,
      probeAbort: null,
      probeRequestId: 0,
      probeInFlight: false,
      playerReconnectTimer: null,
      playerReconnectAt: null,
      playerReconnectAttempt: 0,
      manifestAttempt: 0,
      manifestRetryInfo: null,
      manifestNextRetryAt: null,
      consecutiveManifestOk: 0,
      consecutiveManifestFail: 0,
      lastProbeStatus: null,
      lastProbeAt: null,
      lastManifestOkAt: null,
      stable: false,
      manifestKind: null,
      mediaSequence: null,
      mediaSequenceDelta: null,
      mediaSequenceChangedAt: null,
      mediaSequenceSource: null,
      discontinuity: createDiscontinuityTracker(),
      bitrateBps: null,
      bitrateHint: '清单/档位声明值',
      resolution: null,
      resolutionSource: null,
      reconnectCount: 0,
      status: 'idle',
      statusDetail: '',
      firstFrameStartedAt: null,
      firstFrameMs: null,
      firstFrameCaptured: false,
      firstFrameFallbackTimer: null,
      rvfcHandle: null,
      shouldPlay: false,
      userPaused: false,
      tearingDown: false,
      lastError: null,
      manualReloading: false,
      lastLevelObservationAt: null,
      nativeErrorHandled: false
    };
  }

  function statusDisplay(status) {
    var map = {
      idle: '未开始',
      connecting: '连接中',
      buffering: '缓冲中',
      playing: '播放中',
      paused: '已暂停',
      reloading: '重载中',
      retrying: '等待重试',
      reconnecting: '重连中',
      disconnected: '已断开',
      ended: '已结束',
      error: '错误',
      unsupported: '不支持'
    };
    return map[status] || '未开始';
  }

  function statusHint() {
    switch (runtime.status) {
      case 'connecting':
        return '正在加载清单并建立播放器。';
      case 'buffering':
        return '已连接，等待足够缓冲与首帧。';
      case 'playing':
        return '已开始渲染；清单观测仍会持续进行。';
      case 'paused':
        return runtime.statusDetail || '点击“播放 / 连接”继续。';
      case 'reloading':
        return '正在立即重新抓取清单，不计入重连。';
      case 'retrying':
        return runtime.statusDetail || '等待自动重试。';
      case 'reconnecting':
        return runtime.statusDetail || '正在重新建立播放器。';
      case 'disconnected':
        return '已停止播放与清单抓取；点击“重连”可恢复。';
      case 'ended':
        return '播放已结束（VOD 或清单结束）。';
      case 'error':
        return runtime.statusDetail || '请查看下方错误区域。';
      case 'unsupported':
        return runtime.statusDetail || '当前浏览器不支持 hls.js (MSE) 或原生 HLS。';
      default:
        return '等待输入 HLS 地址。';
    }
  }

  function detectBrowserEngine() {
    var video = els.video;
    var nativeSupported = typeof video.canPlayType === 'function' && (
      video.canPlayType('application/vnd.apple.mpegurl') !== '' ||
      video.canPlayType('application/x-mpegURL') !== ''
    );
    var ua = global.navigator && global.navigator.userAgent ? global.navigator.userAgent : '';
    var platform = global.navigator && global.navigator.platform ? global.navigator.platform : '';
    var touchPoints = global.navigator && global.navigator.maxTouchPoints ? global.navigator.maxTouchPoints : 0;
    var isIOS = /iPad|iPhone|iPod/.test(ua) || (platform === 'MacIntel' && touchPoints > 1);
    var isSafari = /Safari\//.test(ua) && !/Chrome\/|Chromium\/|CriOS\/|Edg\/|EdgiOS\/|OPR\/|Android/.test(ua);
    var hlsSupported = false;
    try {
      hlsSupported = typeof global.Hls !== 'undefined' &&
        typeof global.Hls.isSupported === 'function' &&
        global.Hls.isSupported();
    } catch (_) {
      hlsSupported = false;
    }

    if ((isSafari || isIOS) && nativeSupported) {
      return 'native-safari';
    }
    if (hlsSupported) {
      return 'hlsjs';
    }
    if (nativeSupported) {
      return 'native';
    }
    return 'unsupported';
  }

  function engineLabel(engine) {
    if (engine === 'hlsjs') {
      var version = global.Hls && global.Hls.version ? global.Hls.version : '未知版本';
      return 'hls.js ' + version;
    }
    if (engine === 'native-safari') {
      return 'Safari / iOS 原生 HLS';
    }
    if (engine === 'native') {
      return '浏览器原生 HLS';
    }
    return '不支持';
  }

  function updateEngineBadge(engine) {
    if (!els || !els.engineBadge) {
      return;
    }
    els.engineBadge.textContent = '引擎：' + engineLabel(engine || detectBrowserEngine());
  }

  function clearTimer(timer) {
    if (timer !== null && timer !== undefined) {
      global.clearTimeout(timer);
    }
    return null;
  }

  function clearProbeTimer() {
    runtime.probeTimer = clearTimer(runtime.probeTimer);
  }

  function clearPlayerReconnectTimer() {
    runtime.playerReconnectTimer = clearTimer(runtime.playerReconnectTimer);
    runtime.playerReconnectAt = null;
  }

  function clearFirstFrameCallback() {
    if (!runtime || !els) {
      return;
    }
    runtime.firstFrameFallbackTimer = clearTimer(runtime.firstFrameFallbackTimer);
    if (runtime.rvfcHandle !== null && runtime.rvfcHandle !== undefined &&
      typeof els.video.cancelVideoFrameCallback === 'function') {
      try {
        els.video.cancelVideoFrameCallback(runtime.rvfcHandle);
      } catch (_) {
        // The callback may already have fired or the browser may reject stale handles.
      }
    }
    runtime.rvfcHandle = null;
  }

  function registerFirstFrameCallback(generation) {
    clearFirstFrameCallback();
    if (typeof els.video.requestVideoFrameCallback === 'function') {
      try {
        runtime.rvfcHandle = els.video.requestVideoFrameCallback(function () {
          if (runtime.active && runtime.playerGeneration === generation) {
            markFirstFrame();
          }
        });
      } catch (_) {
        runtime.rvfcHandle = null;
      }
    }
  }

  function markFirstFrame() {
    if (!runtime.active || runtime.firstFrameCaptured || runtime.firstFrameStartedAt === null) {
      return;
    }
    runtime.firstFrameMs = Math.max(0, nowMs() - runtime.firstFrameStartedAt);
    runtime.firstFrameCaptured = true;
    runtime.firstFrameFallbackTimer = clearTimer(runtime.firstFrameFallbackTimer);
    runtime.rvfcHandle = null;
    render();
  }

  function abortProbe() {
    runtime.probeRequestId += 1;
    clearProbeTimer();
    if (runtime.probeAbort) {
      try {
        runtime.probeAbort.abort();
      } catch (_) {
        // Ignore an already-settled AbortController.
      }
      runtime.probeAbort = null;
    }
    runtime.probeInFlight = false;
  }

  function destroyPlayer() {
    clearPlayerReconnectTimer();
    clearFirstFrameCallback();
    if (runtime.hls) {
      try {
        runtime.hls.destroy();
      } catch (_) {
        // A destroyed Hls instance is already inert.
      }
      runtime.hls = null;
    }
    if (els && els.video) {
      try {
        els.video.pause();
      } catch (_) {
        // Ignore media teardown errors.
      }
      els.video.removeAttribute('src');
      try {
        els.video.load();
      } catch (_) {
        // Ignore load teardown errors.
      }
    }
  }

  function resetConnectionObservations() {
    clearProbeTimer();
    clearPlayerReconnectTimer();
    clearFirstFrameCallback();
    runtime.probeInFlight = false;
    runtime.manifestAttempt = 0;
    runtime.manifestRetryInfo = null;
    runtime.manifestNextRetryAt = null;
    runtime.consecutiveManifestOk = 0;
    runtime.consecutiveManifestFail = 0;
    runtime.lastProbeStatus = null;
    runtime.lastProbeAt = null;
    runtime.lastManifestOkAt = null;
    runtime.stable = false;
    runtime.manifestKind = null;
    runtime.playerReconnectAttempt = 0;
    runtime.playerReconnectAt = null;
    runtime.bitrateBps = null;
    runtime.bitrateHint = '清单/档位声明值';
    runtime.resolution = null;
    runtime.resolutionSource = null;
    runtime.firstFrameStartedAt = null;
    runtime.firstFrameMs = null;
    runtime.firstFrameCaptured = false;
    runtime.firstFrameFallbackTimer = null;
    runtime.rvfcHandle = null;
    runtime.nativeErrorHandled = false;
    runtime.manualReloading = false;
    runtime.lastLevelObservationAt = null;
  }

  function resetForNewSession() {
    resetConnectionObservations();
    runtime.reconnectCount = 0;
    runtime.mediaSequence = null;
    runtime.mediaSequenceDelta = null;
    runtime.mediaSequenceChangedAt = null;
    runtime.mediaSequenceSource = null;
    runtime.discontinuity = createDiscontinuityTracker();
    runtime.lastError = null;
    runtime.status = 'idle';
    runtime.statusDetail = '';
  }

  function recordError(error) {
    runtime.lastError = Object.assign({
      source: 'unknown',
      status: null,
      retryAfter: null,
      message: '',
      at: Date.now(),
      recovered: false,
      recoveredAt: null,
      autoRetryAt: null,
      autoRetryAttempt: null
    }, error || {});
    render();
  }

  function markErrorRecovered(now) {
    if (runtime.lastError && !runtime.lastError.recovered) {
      runtime.lastError.recovered = true;
      runtime.lastError.recoveredAt = Number.isFinite(now) ? now : Date.now();
      runtime.lastError.autoRetryAt = null;
      runtime.lastError.autoRetryAttempt = null;
    }
  }

  function setStatus(status, detail) {
    runtime.status = status;
    runtime.statusDetail = detail || '';
    render();
  }

  function finishManualReload(autoRetry) {
    if (!runtime.manualReloading) {
      return;
    }
    runtime.manualReloading = false;
    if (!runtime.active) {
      runtime.status = 'disconnected';
      runtime.statusDetail = '已断开。';
      return;
    }
    if (runtime.userPaused || els.video.paused) {
      if (runtime.userPaused) {
        runtime.status = 'paused';
        runtime.statusDetail = '已手动暂停。';
      } else if (autoRetry) {
        runtime.status = 'retrying';
        runtime.statusDetail = '清单重载失败，等待自动重试。';
      } else {
        runtime.status = 'paused';
        runtime.statusDetail = '播放器已暂停。';
      }
      return;
    }
    if (els.video.readyState >= 2) {
      runtime.status = 'playing';
      runtime.statusDetail = '已开始渲染。';
    } else if (autoRetry) {
      runtime.status = 'retrying';
      runtime.statusDetail = '清单重载失败，等待自动重试。';
    } else {
      runtime.status = runtime.hls ? 'buffering' : 'connecting';
      runtime.statusDetail = '等待播放器恢复。';
    }
  }

  function showInputError(message) {
    recordError({
      source: 'input',
      status: null,
      retryAfter: null,
      message: message
    });
    if (!runtime.active) {
      runtime.status = 'idle';
      runtime.statusDetail = '等待有效 HLS 地址';
      render();
    }
  }

  function scheduleProbe(delayMs) {
    clearProbeTimer();
    var token = runtime.sessionToken;
    runtime.probeTimer = global.setTimeout(function () {
      runtime.probeTimer = null;
      if (runtime.active && runtime.sessionToken === token) {
        probeManifest();
      }
    }, Math.max(0, delayMs));
  }

  function isCurrentProbe(token, requestId) {
    return runtime.active &&
      runtime.sessionToken === token &&
      runtime.probeRequestId === requestId;
  }

  function cancelResponseBody(response) {
    try {
      if (response && response.body && typeof response.body.cancel === 'function') {
        var result = response.body.cancel();
        if (result && typeof result.catch === 'function') {
          result.catch(function () {});
        }
      }
    } catch (_) {
      // Best-effort release of an unread error response body.
    }
  }

  function updateMediaSequence(parsed, source, now) {
    if (!parsed || parsed.mediaSequence === null || parsed.mediaSequence === undefined) {
      return;
    }
    if (runtime.mediaSequence === null) {
      runtime.mediaSequence = parsed.mediaSequence;
      runtime.mediaSequenceSource = source;
      return;
    }
    if (parsed.mediaSequence !== runtime.mediaSequence) {
      runtime.mediaSequenceDelta = parsed.mediaSequence - runtime.mediaSequence;
      runtime.mediaSequenceChangedAt = now;
      runtime.mediaSequence = parsed.mediaSequence;
      runtime.mediaSequenceSource = source;
    } else if (source === 'probe') {
      runtime.mediaSequenceSource = source;
    }
  }

  function updateBitrateFromManifest(parsed) {
    if (!parsed) {
      return;
    }
    if (parsed.isMedia && Number.isFinite(parsed.bitrateKbps) && parsed.bitrateKbps > 0) {
      runtime.bitrateBps = parsed.bitrateKbps * 1000;
      runtime.bitrateHint = '来自 EXT-X-BITRATE（声明值）';
      return;
    }
    if (parsed.isMaster && Array.isArray(parsed.variants) && parsed.variants.length === 1) {
      var variant = parsed.variants[0];
      if (!Number.isFinite(runtime.bitrateBps) && variant.bandwidth > 0) {
        runtime.bitrateBps = variant.bandwidth;
        runtime.bitrateHint = '来自主清单唯一档位（声明值）';
      }
      if (!runtime.resolution && variant.resolution) {
        runtime.resolution = variant.resolution;
        runtime.resolutionSource = 'manifest';
      }
    }
  }

  function updateLevelInfo(level) {
    if (!level) {
      return;
    }
    var width = Number(level.width);
    var height = Number(level.height);
    var bitrate = Number(level.bitrate);
    if (width > 0 && height > 0) {
      runtime.resolution = { width: width, height: height };
      runtime.resolutionSource = 'hls-level';
    }
    if (bitrate > 0) {
      runtime.bitrateBps = bitrate;
      runtime.bitrateHint = '来自 hls.js 当前档位（声明值）';
    }
  }

  function applyParsedObservation(parsed, source, now) {
    if (!parsed || !parsed.ok) {
      return;
    }
    if (parsed.isMedia && !parsed.isMaster) {
      // The periodic no-store probe is the primary media-sequence observer for
      // direct media playlists. hls.js details are used for master playlists or
      // when the probe could not observe a sequence yet.
      if (source !== 'hls-level' || runtime.manifestKind === 'master' || runtime.mediaSequence === null) {
        updateMediaSequence(parsed, source, now);
      }
      updateDiscontinuityTracker(runtime.discontinuity, parsed, now);
      updateBitrateFromManifest(parsed);
    } else if (parsed.isMaster) {
      updateBitrateFromManifest(parsed);
    }
  }

  function schedulePlayerReconnect(delayMs, reason, attempt) {
    if (!runtime.active) {
      return;
    }
    clearPlayerReconnectTimer();
    var nextAttempt = Number.isFinite(attempt) && attempt > 0
      ? Math.floor(attempt)
      : runtime.playerReconnectAttempt + 1;
    runtime.playerReconnectAttempt = nextAttempt;
    runtime.playerReconnectAt = Date.now() + delayMs;
    if (runtime.lastError) {
      runtime.lastError.autoRetryAt = runtime.playerReconnectAt;
      runtime.lastError.autoRetryAttempt = nextAttempt;
    }
    var token = runtime.sessionToken;
    runtime.playerReconnectTimer = global.setTimeout(function () {
      runtime.playerReconnectTimer = null;
      runtime.playerReconnectAt = null;
      if (!runtime.active || runtime.sessionToken !== token) {
        return;
      }
      beginConnection({ isReconnect: true, reason: reason });
    }, Math.max(0, delayMs));
    runtime.status = 'retrying';
    runtime.statusDetail = '将在 ' + (delayMs / 1000).toFixed(1) + ' 秒后自动重连（第 ' + nextAttempt + ' 次）';
    render();
  }

  function deferPendingPlayerReconnect(delayMs) {
    if (!runtime.active || !runtime.playerReconnectTimer) {
      return;
    }
    var token = runtime.sessionToken;
    clearPlayerReconnectTimer();
    runtime.playerReconnectAt = Date.now() + delayMs;
    if (runtime.lastError) {
      runtime.lastError.autoRetryAt = runtime.playerReconnectAt;
    }
    runtime.playerReconnectTimer = global.setTimeout(function () {
      runtime.playerReconnectTimer = null;
      runtime.playerReconnectAt = null;
      if (!runtime.active || runtime.sessionToken !== token) {
        return;
      }
      beginConnection({ isReconnect: true, reason: 'retry-after' });
    }, Math.max(0, delayMs));
    if (runtime.status === 'retrying') {
      runtime.statusDetail = '将在 ' + (delayMs / 1000).toFixed(1) +
        ' 秒后自动重连（第 ' + runtime.playerReconnectAttempt + ' 次）';
      render();
    }
  }

  function handleManifestHttpFailure(status, retryAfterRaw, token, requestId) {
    if (!isCurrentProbe(token, requestId)) {
      return;
    }
    var now = Date.now();
    runtime.consecutiveManifestOk = 0;
    runtime.consecutiveManifestFail += 1;
    runtime.stable = false;
    runtime.lastProbeStatus = status;
    runtime.lastProbeAt = now;
    var retryAfter = parseRetryAfter(retryAfterRaw, now);
    var autoRetry = status === 429 || status === 503 || status >= 500;

    if (autoRetry) {
      runtime.manifestAttempt += 1;
      var delay = computeRetryDelayMs(runtime.manifestAttempt, retryAfter.delayMs);
      var nextAt = now + delay;
      runtime.manifestRetryInfo = {
        status: status,
        retryAfter: retryAfter,
        delayMs: delay,
        attempt: runtime.manifestAttempt,
        at: now,
        nextAt: nextAt
      };
      runtime.manifestNextRetryAt = nextAt;
      recordError({
        source: 'manifest',
        status: status,
        retryAfter: retryAfter,
        message: status === 429
          ? '请求过多；按 Retry-After/指数退避自动重试。'
          : status === 503
            ? '服务暂不可用；按 Retry-After/指数退避自动重试。'
            : '服务端错误；按指数退避自动重试。',
        at: now,
        autoRetryAt: nextAt,
        autoRetryAttempt: runtime.manifestAttempt
      });
      deferPendingPlayerReconnect(delay);
      scheduleProbe(delay);
      finishManualReload(true);
      render();
      return;
    }

    runtime.manifestAttempt = 0;
    runtime.manifestRetryInfo = null;
    runtime.manifestNextRetryAt = null;
    if (status === 404 || status === 410) {
      clearPlayerReconnectTimer();
      runtime.playerReconnectAttempt = 0;
    }
    recordError({
      source: 'manifest',
      status: status,
      retryAfter: retryAfter,
      message: status === 404 || status === 410
        ? '地址不存在或已失效；不会自动重试，请检查地址或手动重载/重连。'
        : '清单请求被拒绝；不会自动重试。',
      at: now
    });
    finishManualReload(false);
    render();
  }

  function handleManifestInvalid(errorMessage, status, token, requestId) {
    if (!isCurrentProbe(token, requestId)) {
      return;
    }
    var now = Date.now();
    runtime.consecutiveManifestOk = 0;
    runtime.consecutiveManifestFail += 1;
    runtime.stable = false;
    runtime.lastProbeStatus = status;
    runtime.lastProbeAt = now;
    runtime.manifestAttempt += 1;
    var delay = computeRetryDelayMs(runtime.manifestAttempt, null);
    var nextAt = now + delay;
    runtime.manifestRetryInfo = {
      status: status,
      retryAfter: parseRetryAfter(null, now),
      delayMs: delay,
      attempt: runtime.manifestAttempt,
      at: now,
      nextAt: nextAt
    };
    runtime.manifestNextRetryAt = nextAt;
    recordError({
      source: 'manifest',
      status: status,
      retryAfter: runtime.manifestRetryInfo.retryAfter,
      message: errorMessage + '（HTTP 200 不算有效清单，按退避重试）',
      at: now,
      autoRetryAt: nextAt,
      autoRetryAttempt: runtime.manifestAttempt
    });
    scheduleProbe(delay);
    finishManualReload(true);
    render();
  }

  function handleManifestNetworkFailure(timedOut, token, requestId) {
    if (!isCurrentProbe(token, requestId)) {
      return;
    }
    var now = Date.now();
    runtime.consecutiveManifestOk = 0;
    runtime.consecutiveManifestFail += 1;
    runtime.stable = false;
    runtime.lastProbeStatus = null;
    runtime.lastProbeAt = now;
    runtime.manifestAttempt += 1;
    var delay = computeRetryDelayMs(runtime.manifestAttempt, null);
    var nextAt = now + delay;
    runtime.manifestRetryInfo = {
      status: null,
      retryAfter: parseRetryAfter(null, now),
      delayMs: delay,
      attempt: runtime.manifestAttempt,
      at: now,
      nextAt: nextAt
    };
    runtime.manifestNextRetryAt = nextAt;
    recordError({
      source: 'manifest',
      status: null,
      retryAfter: null,
      message: timedOut
        ? '清单抓取超时（8 秒），按退避自动重试。'
        : '清单抓取失败（网络错误或 CORS 被拒绝），按退避自动重试。',
      at: now,
      autoRetryAt: nextAt,
      autoRetryAttempt: runtime.manifestAttempt
    });
    scheduleProbe(delay);
    finishManualReload(true);
    render();
  }

  function handleManifestSuccess(parsed, status, token, requestId) {
    if (!isCurrentProbe(token, requestId)) {
      return;
    }
    var now = Date.now();
    runtime.consecutiveManifestOk += 1;
    runtime.consecutiveManifestFail = 0;
    runtime.stable = isManifestStable(runtime.consecutiveManifestOk);
    runtime.lastProbeStatus = status;
    runtime.lastProbeAt = now;
    runtime.lastManifestOkAt = now;
    runtime.manifestKind = parsed.isMaster ? 'master' : 'media';
    runtime.manifestAttempt = 0;
    runtime.manifestRetryInfo = null;
    runtime.manifestNextRetryAt = null;
    applyParsedObservation(parsed, 'probe', now);

    if (runtime.lastError && !runtime.lastError.recovered && runtime.lastError.source === 'manifest') {
      markErrorRecovered(now);
    }
    scheduleProbe(MANIFEST_POLL_INTERVAL_MS);
    finishManualReload(false);
    render();
  }

  function probeManifest(options) {
    var manual = Boolean(options && options.manual);
    if (!runtime.active || !runtime.sessionUrl) {
      return;
    }
    if (typeof global.fetch !== 'function' || typeof global.AbortController !== 'function') {
      recordError({
        source: 'manifest',
        status: null,
        retryAfter: null,
        message: '当前浏览器缺少 fetch/AbortController，无法执行 no-store 清单观测。'
      });
      return;
    }
    if (runtime.probeInFlight && !manual) {
      return;
    }
    clearProbeTimer();
    if (manual && runtime.probeAbort) {
      try {
        runtime.probeAbort.abort();
      } catch (_) {
        // Ignore an already-settled AbortController.
      }
    }

    var token = runtime.sessionToken;
    var requestId = runtime.probeRequestId + 1;
    runtime.probeRequestId = requestId;
    var controller = new global.AbortController();
    runtime.probeAbort = controller;
    runtime.probeInFlight = true;
    var timedOut = false;
    var timeoutId = global.setTimeout(function () {
      timedOut = true;
      try {
        controller.abort();
      } catch (_) {
        // Ignore abort races.
      }
    }, MANIFEST_FETCH_TIMEOUT_MS);

    function finish() {
      global.clearTimeout(timeoutId);
      if (requestId === runtime.probeRequestId) {
        runtime.probeInFlight = false;
        if (runtime.probeAbort === controller) {
          runtime.probeAbort = null;
        }
      }
    }

    global.fetch(runtime.sessionUrl, {
      method: 'GET',
      cache: 'no-store',
      credentials: 'omit',
      redirect: 'follow',
      referrerPolicy: 'no-referrer',
      headers: {
        Accept: 'application/vnd.apple.mpegurl, application/x-mpegURL, application/x-mpegurl, text/plain, */*'
      },
      signal: controller.signal
    }).then(function (response) {
      if (!isCurrentProbe(token, requestId)) {
        return null;
      }
      var status = response.status;
      var retryAfterRaw = response.headers ? response.headers.get('Retry-After') : null;
      runtime.lastProbeStatus = status;
      runtime.lastProbeAt = Date.now();
      if (!response.ok) {
        cancelResponseBody(response);
        handleManifestHttpFailure(status, retryAfterRaw, token, requestId);
        return null;
      }
      return response.text().then(function (text) {
        if (!isCurrentProbe(token, requestId)) {
          return;
        }
        var parsed = parseManifest(text);
        if (!parsed.ok) {
          handleManifestInvalid(parsed.error, status, token, requestId);
          return;
        }
        handleManifestSuccess(parsed, status, token, requestId);
      });
    }).catch(function (error) {
      if (!isCurrentProbe(token, requestId)) {
        return;
      }
      if (error && error.name === 'AbortError' && !timedOut) {
        return;
      }
      handleManifestNetworkFailure(timedOut, token, requestId);
    }).finally(finish);
  }

  function requestPlay() {
    if (!runtime.active) {
      return;
    }
    runtime.shouldPlay = true;
    var playResult;
    try {
      playResult = els.video.play();
    } catch (error) {
      handlePlayRejection(error);
      return;
    }
    if (playResult && typeof playResult.catch === 'function') {
      playResult.catch(handlePlayRejection);
    }
  }

  function handlePlayRejection(error) {
    if (!runtime.active || runtime.tearingDown) {
      return;
    }
    var name = error && error.name ? String(error.name) : '';
    if (name === 'AbortError') {
      return;
    }
    if (name === 'NotAllowedError') {
      runtime.shouldPlay = false;
      setStatus('paused', '浏览器阻止自动播放，请点击“播放 / 连接”。');
      return;
    }
    var message = name === 'NotSupportedError'
      ? '浏览器不支持该视频源格式。'
      : '播放请求失败（' + (name || '未知错误') + '）。';
    recordError({
      source: 'playback',
      status: null,
      retryAfter: null,
      message: message
    });
    setStatus('error', message);
  }

  function updateVideoResolution() {
    var width = els.video.videoWidth;
    var height = els.video.videoHeight;
    if (width > 0 && height > 0) {
      runtime.resolution = { width: width, height: height };
      runtime.resolutionSource = 'video';
    }
  }

  function hlsErrorMessage(data) {
    var details = data && data.details ? String(data.details) : '';
    var safeCode = details.replace(/[^a-zA-Z0-9_-]/g, '').slice(0, 64);
    var message = 'HLS 播放器错误';
    if (/manifestLoadTimeOut/i.test(details)) {
      message = '清单加载超时';
    } else if (/manifestLoadError/i.test(details)) {
      message = '清单加载失败';
    } else if (/manifestParsingError/i.test(details)) {
      message = '清单解析失败';
    } else if (/manifestIncompatibleCodecsError/i.test(details)) {
      message = '清单声明的编码不兼容';
    } else if (/levelLoadTimeOut/i.test(details)) {
      message = '媒体清单加载超时';
    } else if (/levelLoadError/i.test(details)) {
      message = '媒体清单加载失败';
    } else if (/fragLoadTimeOut/i.test(details)) {
      message = '分片加载超时';
    } else if (/fragLoadError/i.test(details)) {
      message = '分片加载失败';
    } else if (/bufferStalledError/i.test(details)) {
      message = '缓冲停滞';
    } else if (/bufferAppend|bufferAddCodec|bufferIncompatible/i.test(details)) {
      message = '媒体缓冲写入失败';
    } else if (/keyLoad/i.test(details)) {
      message = '解密密钥加载失败';
    } else if (/mediaError/i.test(details)) {
      message = '媒体解码/播放错误';
    }
    return safeCode ? message + '（' + safeCode + '）' : message;
  }

  function shouldAutoReconnectHls(data, status) {
    if (status === 404 || status === 410) {
      return false;
    }
    var details = data && data.details ? String(data.details) : '';
    if (/manifestParsing|incompatibleCodecs|keySystem|keyLoad|decrypt/i.test(details)) {
      return false;
    }
    if (data && data.type === 'networkError') {
      return true;
    }
    return /timeout|stalled|fragLoad|levelLoad|manifestLoad|buffer/i.test(details);
  }

  function handleHlsFatalError(data) {
    if (!runtime.active || !data) {
      return;
    }
    var status = data.response && Number.isFinite(Number(data.response.code)) && Number(data.response.code) > 0
      ? Number(data.response.code)
      : null;
    var retryAfterRaw = readHeaderFromNetworkDetails(data.networkDetails, 'Retry-After');
    var retryAfter = retryAfterRaw
      ? parseRetryAfter(retryAfterRaw, Date.now())
      : (runtime.manifestRetryInfo && runtime.manifestRetryInfo.status === status
        ? runtime.manifestRetryInfo.retryAfter
        : null);
    var message = hlsErrorMessage(data);
    recordError({
      source: 'player',
      status: status,
      retryAfter: retryAfter,
      message: message
    });
    setStatus('error', message);

    if (!shouldAutoReconnectHls(data, status)) {
      return;
    }
    if (runtime.playerReconnectTimer !== null) {
      if (status === 429 || status === 503) {
        var retryDelay = computeRetryDelayMs(
          runtime.playerReconnectAttempt,
          retryAfter && Number.isFinite(retryAfter.delayMs) ? retryAfter.delayMs : null
        );
        deferPendingPlayerReconnect(retryDelay);
      }
      return;
    }
    var attempt = runtime.playerReconnectAttempt + 1;
    var delay = computeRetryDelayMs(
      attempt,
      retryAfter && Number.isFinite(retryAfter.delayMs) ? retryAfter.delayMs : null
    );
    schedulePlayerReconnect(delay, 'hls-fatal', attempt);
  }

  function handleNativeVideoError() {
    if (!runtime.active || runtime.tearingDown || runtime.engine !== 'native' && runtime.engine !== 'native-safari') {
      return;
    }
    var code = els.video.error ? els.video.error.code : 0;
    if (code === 1) {
      return;
    }
    var probeInfo = runtime.manifestRetryInfo;
    var status = null;
    if (probeInfo && Number.isFinite(probeInfo.status)) {
      status = probeInfo.status;
    } else if (runtime.lastProbeStatus === 404 || runtime.lastProbeStatus === 410) {
      status = runtime.lastProbeStatus;
    }
    var retryAfter = probeInfo && probeInfo.status === status ? probeInfo.retryAfter : null;
    var messages = {
      2: '原生 HLS 网络错误（浏览器未提供 HTTP 状态码）。',
      3: '原生 HLS 解码错误。',
      4: '原生 HLS 无法加载或播放该地址（可能为 404/503、格式或 CORS 问题）。'
    };
    var message = messages[code] || '原生 HLS 播放错误。';
    recordError({
      source: 'native',
      status: status,
      retryAfter: retryAfter,
      message: message
    });
    setStatus('error', message);

    if (status === 404 || status === 410) {
      return;
    }
    if (code !== 2 && code !== 4) {
      return;
    }
    if (runtime.playerReconnectTimer !== null) {
      if (status === 429 || status === 503) {
        var retryDelay = computeRetryDelayMs(
          runtime.playerReconnectAttempt,
          retryAfter && Number.isFinite(retryAfter.delayMs) ? retryAfter.delayMs : null
        );
        deferPendingPlayerReconnect(retryDelay);
      }
      return;
    }
    var attempt = runtime.playerReconnectAttempt + 1;
    var delay = computeRetryDelayMs(
      attempt,
      retryAfter && Number.isFinite(retryAfter.delayMs) ? retryAfter.delayMs : null
    );
    schedulePlayerReconnect(delay, 'native-error', attempt);
  }

  function createHlsPlayer(generation, token) {
    var HlsCtor = global.Hls;
    if (!HlsCtor || typeof HlsCtor !== 'function') {
      recordError({
        source: 'player',
        status: null,
        retryAfter: null,
        message: '本地 vendor/hls.min.js 未加载；Chrome/Edge/Firefox 需要该文件，Safari/iOS 可使用原生 HLS。'
      });
      runtime.status = 'unsupported';
      runtime.statusDetail = '本地 hls.js 未加载';
      return false;
    }

    var hls;
    try {
      hls = new HlsCtor({
        debug: false,
        enableWorker: true,
        lowLatencyMode: true,
        backBufferLength: 60,
        manifestLoadingMaxRetry: 2,
        manifestLoadingRetryDelay: 1000,
        manifestLoadingMaxRetryTimeout: 8000,
        levelLoadingMaxRetry: 2,
        levelLoadingRetryDelay: 1000,
        levelLoadingMaxRetryTimeout: 8000,
        fragLoadingMaxRetry: 3,
        fragLoadingRetryDelay: 1000,
        fragLoadingMaxRetryTimeout: 8000,
        fetchSetup: function (context, initParams) {
          initParams.cache = 'no-store';
          initParams.credentials = 'omit';
          initParams.referrerPolicy = 'no-referrer';
          return new global.Request(context.url, initParams);
        },
        xhrSetup: function (xhr) {
          try {
            xhr.withCredentials = false;
          } catch (_) {
            // XHR implementations without withCredentials still keep the URL in-memory only.
          }
        }
      });
    } catch (_) {
      recordError({
        source: 'player',
        status: null,
        retryAfter: null,
        message: 'hls.js 初始化失败（当前浏览器可能不支持 MSE）。'
      });
      runtime.status = 'unsupported';
      runtime.statusDetail = 'hls.js 初始化失败';
      return false;
    }

    runtime.hls = hls;
    function isCurrent() {
      return runtime.active &&
        runtime.sessionToken === token &&
        runtime.playerGeneration === generation &&
        runtime.hls === hls;
    }

    hls.on(HlsCtor.Events.MANIFEST_PARSED, function (_, data) {
      if (!isCurrent()) {
        return;
      }
      var levels = data && Array.isArray(data.levels) ? data.levels : [];
      if (levels.length === 1) {
        updateLevelInfo(levels[0]);
      } else if (hls.currentLevel >= 0 && hls.levels && hls.levels[hls.currentLevel]) {
        updateLevelInfo(hls.levels[hls.currentLevel]);
      }
      runtime.status = 'buffering';
      runtime.statusDetail = '清单已解析，等待首帧。';
      if (runtime.shouldPlay) {
        requestPlay();
      }
      render();
    });

    function observeLevelDetails(details) {
      if (!isCurrent() || !details || typeof details.m3u8 !== 'string') {
        return;
      }
      var parsed = parseManifest(details.m3u8);
      if (parsed.ok && parsed.isMedia) {
        var now = Date.now();
        applyParsedObservation(parsed, 'hls-level', now);
        runtime.lastLevelObservationAt = now;
      }
    }

    hls.on(HlsCtor.Events.LEVEL_LOADED, function (_, data) {
      if (!isCurrent()) {
        return;
      }
      if (data && data.levelInfo) {
        updateLevelInfo(data.levelInfo);
      }
      if (data && data.details) {
        observeLevelDetails(data.details);
      }
      render();
    });

    hls.on(HlsCtor.Events.LEVEL_UPDATED, function (_, data) {
      if (!isCurrent()) {
        return;
      }
      if (data && data.details) {
        observeLevelDetails(data.details);
      }
      render();
    });

    hls.on(HlsCtor.Events.LEVEL_SWITCHED, function (_, data) {
      if (!isCurrent() || !data || !hls.levels) {
        return;
      }
      var level = hls.levels[data.level];
      if (level) {
        updateLevelInfo(level);
      }
      render();
    });

    hls.on(HlsCtor.Events.ERROR, function (_, data) {
      if (!isCurrent() || !data || !data.fatal) {
        return;
      }
      handleHlsFatalError(data);
    });

    try {
      hls.attachMedia(els.video);
      hls.loadSource(runtime.sessionUrl);
    } catch (_) {
      recordError({
        source: 'player',
        status: null,
        retryAfter: null,
        message: '无法把 HLS 地址交给 hls.js。'
      });
      runtime.status = 'error';
      runtime.statusDetail = 'hls.js 加载失败';
      return false;
    }
    return true;
  }

  function beginConnection(options) {
    if (!runtime.active || !runtime.sessionUrl) {
      return;
    }
    var opts = options || {};
    clearPlayerReconnectTimer();
    clearProbeTimer();
    abortProbe();

    var preserveBackoff = opts.reason === 'hls-fatal' ||
      opts.reason === 'native-error' ||
      opts.reason === 'retry-after';
    var keepPaused = preserveBackoff && runtime.userPaused;
    var previousPlayerAttempt = runtime.playerReconnectAttempt;
    var previousManifestAttempt = runtime.manifestAttempt;

    runtime.playerGeneration += 1;
    var generation = runtime.playerGeneration;
    runtime.tearingDown = true;
    destroyPlayer();
    runtime.tearingDown = false;

    resetConnectionObservations();
    if (preserveBackoff) {
      runtime.playerReconnectAttempt = previousPlayerAttempt;
      runtime.manifestAttempt = previousManifestAttempt;
    }
    runtime.shouldPlay = !keepPaused;
    runtime.userPaused = keepPaused;
    runtime.status = keepPaused ? 'paused' : (opts.isReconnect ? 'reconnecting' : 'connecting');
    runtime.statusDetail = keepPaused
      ? '自动重连完成，保持暂停。'
      : (opts.isReconnect ? '正在重新建立播放器并抓取清单。' : '正在加载清单并建立播放器。');
    if (opts.isReconnect) {
      runtime.reconnectCount += 1;
    }
    runtime.engine = detectBrowserEngine();
    runtime.firstFrameStartedAt = keepPaused ? null : nowMs();
    if (runtime.lastError) {
      runtime.lastError.autoRetryAt = null;
      runtime.lastError.autoRetryAttempt = null;
    }

    updateEngineBadge(runtime.engine);
    if (runtime.engine === 'unsupported') {
      var missingVendor = typeof global.Hls === 'undefined';
      var unsupportedMessage = missingVendor
        ? '本地 vendor/hls.min.js 未加载；Chrome/Edge/Firefox 需要该文件，Safari/iOS 可使用原生 HLS。'
        : '当前浏览器不支持 hls.js (MSE) 或原生 HLS。';
      runtime.active = false;
      runtime.status = 'unsupported';
      runtime.statusDetail = unsupportedMessage;
      recordError({
        source: 'player',
        status: null,
        retryAfter: null,
        message: unsupportedMessage
      });
      return;
    }

    registerFirstFrameCallback(generation);
    var token = runtime.sessionToken;
    if (runtime.engine === 'hlsjs') {
      if (!createHlsPlayer(generation, token)) {
        return;
      }
    } else {
      try {
        els.video.src = runtime.sessionUrl;
        els.video.load();
        requestPlay();
      } catch (_) {
        recordError({
          source: 'native',
          status: null,
          retryAfter: null,
          message: '无法把 HLS 地址交给浏览器原生播放器。'
        });
        runtime.status = 'error';
        runtime.statusDetail = '原生 HLS 加载失败';
        return;
      }
    }

    render();
    probeManifest();
  }

  function startNewSession(url) {
    runtime.sessionToken += 1;
    runtime.active = true;
    runtime.sessionUrl = url;
    runtime.lastUrl = url;
    resetForNewSession();
    beginConnection({ isReconnect: false, reason: 'start' });
  }

  function handlePlayButton() {
    var raw = els.urlInput.value.trim() || runtime.sessionUrl || runtime.lastUrl || '';
    var validated = validateStreamUrl(raw);
    if (!validated.ok) {
      showInputError(validated.error);
      return;
    }
    if (runtime.active && runtime.sessionUrl === validated.url) {
      runtime.userPaused = false;
      runtime.shouldPlay = true;
      if (els.video.paused) {
        if (runtime.firstFrameMs === null && runtime.firstFrameStartedAt === null) {
          runtime.firstFrameStartedAt = nowMs();
        }
        runtime.status = els.video.readyState >= 2 ? 'buffering' : 'connecting';
        runtime.statusDetail = '正在恢复播放。';
        requestPlay();
        render();
      }
      return;
    }
    startNewSession(validated.url);
  }

  function handlePauseButton() {
    if (!runtime.active) {
      return;
    }
    runtime.userPaused = true;
    runtime.shouldPlay = false;
    try {
      els.video.pause();
    } catch (_) {
      // The status below still records the user's intent.
    }
    setStatus('paused', '已手动暂停；点击“播放 / 连接”继续。');
  }

  function handleReloadButton() {
    var raw = els.urlInput.value.trim() || runtime.sessionUrl || runtime.lastUrl || '';
    var validated = validateStreamUrl(raw);
    if (!validated.ok) {
      showInputError(validated.error);
      return;
    }
    if (!runtime.active || runtime.sessionUrl !== validated.url) {
      startNewSession(validated.url);
      return;
    }
    clearProbeTimer();
    runtime.manifestAttempt = 0;
    runtime.manifestRetryInfo = null;
    runtime.manifestNextRetryAt = null;
    runtime.consecutiveManifestOk = 0;
    runtime.consecutiveManifestFail = 0;
    runtime.stable = false;
    runtime.lastError = null;
    runtime.manualReloading = true;
    runtime.status = 'reloading';
    runtime.statusDetail = '正在手动重载清单。';
    if (runtime.hls && typeof runtime.hls.startLoad === 'function') {
      try {
        runtime.hls.startLoad();
      } catch (_) {
        // The independent no-store manifest fetch below is the source of truth.
      }
    }
    probeManifest({ manual: true });
    render();
  }

  function handleDisconnectButton() {
    runtime.sessionToken += 1;
    runtime.active = false;
    runtime.shouldPlay = false;
    runtime.userPaused = false;
    runtime.lastUrl = runtime.sessionUrl || runtime.lastUrl;
    runtime.sessionUrl = null;
    abortProbe();
    clearPlayerReconnectTimer();
    runtime.playerGeneration += 1;
    runtime.tearingDown = true;
    destroyPlayer();
    runtime.tearingDown = false;
    runtime.manifestRetryInfo = null;
    runtime.manifestNextRetryAt = null;
    runtime.playerReconnectAt = null;
    runtime.manualReloading = false;
    if (runtime.lastError) {
      runtime.lastError.autoRetryAt = null;
      runtime.lastError.autoRetryAttempt = null;
    }
    runtime.status = 'disconnected';
    runtime.statusDetail = '已断开。';
    render();
  }

  function handleReconnectButton() {
    var raw = els.urlInput.value.trim() || runtime.sessionUrl || runtime.lastUrl || '';
    var validated = validateStreamUrl(raw);
    if (!validated.ok) {
      showInputError(validated.error);
      return;
    }
    var sameUrl = (runtime.sessionUrl || runtime.lastUrl) === validated.url;
    if (!runtime.active) {
      runtime.sessionToken += 1;
      runtime.active = true;
      runtime.sessionUrl = validated.url;
      runtime.lastUrl = validated.url;
      if (!sameUrl) {
        resetForNewSession();
      } else {
        resetConnectionObservations();
      }
      beginConnection({ isReconnect: true, reason: 'manual' });
      return;
    }
    if (!sameUrl) {
      startNewSession(validated.url);
      return;
    }
    beginConnection({ isReconnect: true, reason: 'manual' });
  }

  function attachVideoEvents() {
    els.video.addEventListener('playing', function () {
      if (!runtime.active || runtime.tearingDown) {
        return;
      }
      runtime.userPaused = false;
      runtime.shouldPlay = true;
      clearPlayerReconnectTimer();
      runtime.playerReconnectAttempt = 0;
      if (!runtime.manifestNextRetryAt && runtime.lastError && !runtime.lastError.recovered) {
        markErrorRecovered(Date.now());
      }
      if (!runtime.firstFrameCaptured) {
        if (typeof els.video.requestVideoFrameCallback !== 'function') {
          markFirstFrame();
        } else {
          var generation = runtime.playerGeneration;
          runtime.firstFrameFallbackTimer = clearTimer(runtime.firstFrameFallbackTimer);
          runtime.firstFrameFallbackTimer = global.setTimeout(function () {
            if (runtime.active &&
              runtime.playerGeneration === generation &&
              !runtime.firstFrameCaptured &&
              els.video.readyState >= 2) {
              markFirstFrame();
            }
          }, FIRST_FRAME_FALLBACK_MS);
        }
      }
      runtime.status = 'playing';
      runtime.statusDetail = '已开始渲染。';
      render();
    });

    els.video.addEventListener('waiting', function () {
      if (!runtime.active || runtime.tearingDown || runtime.userPaused) {
        return;
      }
      setStatus('buffering', '等待缓冲。');
    });

    els.video.addEventListener('stalled', function () {
      if (!runtime.active || runtime.tearingDown || runtime.userPaused) {
        return;
      }
      setStatus('buffering', '网络停滞，等待恢复。');
    });

    els.video.addEventListener('canplay', function () {
      if (!runtime.active || runtime.tearingDown) {
        return;
      }
      if (runtime.shouldPlay && els.video.paused && !runtime.userPaused) {
        requestPlay();
      }
    });

    els.video.addEventListener('pause', function () {
      if (!runtime.active || runtime.tearingDown) {
        return;
      }
      if (!runtime.userPaused) {
        setStatus('paused', '播放器已暂停。');
      }
    });

    els.video.addEventListener('ended', function () {
      if (!runtime.active || runtime.tearingDown) {
        return;
      }
      setStatus('ended', '播放结束（VOD 或清单结束）。');
    });

    els.video.addEventListener('timeupdate', function () {
      if (!runtime.active || runtime.firstFrameCaptured) {
        return;
      }
      if (els.video.readyState >= 2 && els.video.currentTime > 0) {
        markFirstFrame();
      }
    });

    els.video.addEventListener('loadedmetadata', function () {
      updateVideoResolution();
      render();
    });

    els.video.addEventListener('resize', function () {
      updateVideoResolution();
      render();
    });

    els.video.addEventListener('error', handleNativeVideoError);
  }

  function errorHeadline(error) {
    if (error.status !== null && error.status !== undefined) {
      return 'HTTP ' + error.status + ' · ' + statusLabelForCode(error.status);
    }
    if (error.source === 'input') {
      return '输入无效';
    }
    if (error.source === 'manifest') {
      return '清单抓取失败';
    }
    if (error.source === 'player') {
      return 'HLS 播放错误';
    }
    if (error.source === 'native') {
      return '原生 HLS 播放错误';
    }
    if (error.source === 'playback') {
      return '播放请求失败';
    }
    return '错误';
  }

  function errorDetailText(error) {
    var parts = [];
    if (error.status === 429 || error.status === 503 || (error.retryAfter && error.retryAfter.present)) {
      parts.push('Retry-After: ' + formatRetryAfterInfo(error.retryAfter));
    }
    if (error.message) {
      parts.push(error.message);
    }
    return parts.join(' · ') || '未提供更多信息。';
  }

  function renderErrorBox() {
    var box = els.errorBox;
    box.classList.remove('has-error', 'is-recovered');
    if (!runtime.lastError) {
      els.errorTitle.textContent = '暂无错误';
      els.errorDetail.textContent = runtime.active ? '播放与清单观测进行中。' : '等待播放与清单观测。';
      els.retryDetail.textContent = '';
      return;
    }
    var error = runtime.lastError;
    if (error.recovered) {
      box.classList.add('is-recovered');
      els.errorTitle.textContent = '最近错误（已恢复）';
      els.errorDetail.textContent = errorHeadline(error) + ' · ' + errorDetailText(error);
      els.retryDetail.textContent = '恢复时间：' + formatClock(error.recoveredAt);
      return;
    }
    box.classList.add('has-error');
    els.errorTitle.textContent = errorHeadline(error);
    els.errorDetail.textContent = errorDetailText(error);

    if (runtime.playerReconnectTimer !== null && runtime.playerReconnectAt !== null) {
      var playerRemaining = Math.max(0, runtime.playerReconnectAt - Date.now());
      els.retryDetail.textContent = '将在 ' + (playerRemaining / 1000).toFixed(1) +
        ' 秒后自动重连（第 ' + runtime.playerReconnectAttempt + ' 次）。';
    } else if (runtime.manifestNextRetryAt !== null) {
      var manifestRemaining = Math.max(0, runtime.manifestNextRetryAt - Date.now());
      els.retryDetail.textContent = '将在 ' + (manifestRemaining / 1000).toFixed(1) +
        ' 秒后自动抓取清单（第 ' + runtime.manifestAttempt + ' 次）。';
    } else if (runtime.status === 'reconnecting' || runtime.status === 'connecting') {
      els.retryDetail.textContent = '正在尝试恢复。';
    } else if (runtime.status === 'disconnected') {
      els.retryDetail.textContent = '已断开；点击“重连”可重新开始。';
    } else if (error.status === 404 || error.status === 410) {
      els.retryDetail.textContent = '不会自动重试；请检查地址或手动重载/重连。';
    } else {
      els.retryDetail.textContent = '等待手动重载或重连。';
    }
  }

  function render() {
    if (!els) {
      return;
    }
    var label = statusDisplay(runtime.status);
    els.playbackState.textContent = label;
    els.playbackStateHint.textContent = statusHint();
    els.videoStatusChip.textContent = label;
    els.videoStatusChip.dataset.state = runtime.status;

    var overlayStrong = els.videoEmpty.querySelector('strong');
    var overlaySpan = els.videoEmpty.querySelector('span');
    var showEmpty = !runtime.active || !runtime.firstFrameCaptured;
    if (runtime.status === 'playing') {
      showEmpty = false;
    }
    els.videoEmpty.classList.toggle('is-hidden', !showEmpty);
    if (overlayStrong && overlaySpan) {
      if (runtime.status === 'connecting' || runtime.status === 'reconnecting' || runtime.status === 'reloading') {
        overlayStrong.textContent = '正在连接';
        overlaySpan.textContent = '加载清单并建立播放器';
      } else if (runtime.status === 'buffering') {
        overlayStrong.textContent = '缓冲中';
        overlaySpan.textContent = '等待首帧与足够缓冲';
      } else if (runtime.status === 'retrying') {
        overlayStrong.textContent = '等待重试';
        overlaySpan.textContent = '按退避自动重试';
      } else if (runtime.status === 'error' || runtime.status === 'unsupported') {
        overlayStrong.textContent = '播放未建立';
        overlaySpan.textContent = '请查看错误区域';
      } else if (runtime.status === 'paused') {
        overlayStrong.textContent = '已暂停';
        overlaySpan.textContent = '点击“播放 / 连接”继续';
      } else if (runtime.status === 'disconnected') {
        overlayStrong.textContent = '已断开';
        overlaySpan.textContent = '点击“重连”重新开始';
      } else if (runtime.status === 'ended') {
        overlayStrong.textContent = '播放结束';
        overlaySpan.textContent = '清单结束或 VOD 已播放完毕';
      } else {
        overlayStrong.textContent = '等待播放源';
        overlaySpan.textContent = '输入 m3u8 地址并点击“播放 / 连接”';
      }
    }

    els.firstFrame.textContent = formatFirstFrame(runtime.firstFrameMs);
    if (runtime.firstFrameMs !== null) {
      els.firstFrameHint.textContent = '从播放/重连开始计时';
    } else if (runtime.active && runtime.firstFrameStartedAt !== null) {
      els.firstFrameHint.textContent = '计时中，等待首个渲染帧';
    } else {
      els.firstFrameHint.textContent = '尚未测量';
    }

    var buffered = computeBufferedAhead(els.video);
    els.bufferSeconds.textContent = formatBufferSeconds(buffered);
    els.bufferSecondsHint.textContent = '当前位置之后';

    var videoWidth = els.video.videoWidth;
    var videoHeight = els.video.videoHeight;
    var resolution = videoWidth > 0 && videoHeight > 0
      ? { width: videoWidth, height: videoHeight }
      : runtime.resolution;
    els.resolution.textContent = resolution
      ? formatResolution(resolution.width, resolution.height)
      : '—';
    if (videoWidth > 0 && videoHeight > 0) {
      els.resolutionHint.textContent = '来自 video 实际输出';
    } else if (runtime.resolution) {
      els.resolutionHint.textContent = '来自 HLS 当前档位';
    } else {
      els.resolutionHint.textContent = 'video 或当前档位';
    }

    els.bitrate.textContent = formatBitrate(runtime.bitrateBps);
    els.bitrateHint.textContent = runtime.bitrateHint || '清单/档位声明值';

    if (runtime.mediaSequence !== null) {
      els.mediaSequence.textContent = String(runtime.mediaSequence);
      var sequenceHints = [];
      if (runtime.mediaSequenceDelta !== null) {
        var delta = runtime.mediaSequenceDelta;
        var deltaText = delta > 0 ? '+' + delta : String(delta);
        if (delta < 0) {
          deltaText += '（回退）';
        }
        sequenceHints.push('最近变化 ' + deltaText + ' · ' + formatClock(runtime.mediaSequenceChangedAt));
      }
      if (runtime.mediaSequenceSource === 'hls-level') {
        sequenceHints.push('来自 hls.js 已加载子清单');
      } else if (runtime.mediaSequenceSource === 'probe') {
        sequenceHints.push('来自 fetch no-store 周期抓取');
      }
      els.mediaSequenceHint.textContent = sequenceHints.join(' · ') || '已观测';
    } else {
      els.mediaSequence.textContent = '—';
      els.mediaSequenceHint.textContent = runtime.manifestKind === 'master'
        ? '主清单不含 media sequence；hls.js 模式会读取已加载子清单'
        : '等待清单观测';
    }

    var tracker = runtime.discontinuity;
    els.discontinuityCount.textContent = '窗口 ' + tracker.windowCount + ' · 累计 ' + tracker.total;
    var discontinuityHints = [];
    if (tracker.lastMarker) {
      var markerLabel = tracker.lastMarker.sequence !== null && tracker.lastMarker.sequence !== undefined
        ? '#' + tracker.lastMarker.sequence
        : '（无序列）';
      discontinuityHints.push('最近标记 ' + markerLabel + ' · ' + formatClock(tracker.lastMarker.observedAt));
    }
    if (tracker.lastDiscontinuitySequence !== null && tracker.lastDiscontinuitySequence !== undefined) {
      discontinuityHints.push('DISCONTINUITY-SEQUENCE: ' + tracker.lastDiscontinuitySequence);
    }
    els.discontinuityHint.textContent = discontinuityHints.join(' · ') || '尚未观察到标记';

    els.reconnectCount.textContent = String(runtime.reconnectCount);
    els.reconnectHint.textContent = runtime.reconnectCount > 0
      ? '自动或手动重连累计'
      : '自动或手动重连';

    if (runtime.lastProbeStatus === null && runtime.consecutiveManifestFail === 0) {
      els.manifestObservation.textContent = '尚未抓取';
      els.manifestObservationHint.textContent = '连续 ' + STABLE_MANIFEST_SUCCESSES + ' 次有效 HTTP 200 后才标为稳定观测';
    } else if (runtime.consecutiveManifestOk > 0) {
      els.manifestObservation.textContent = 'HTTP ' + runtime.lastProbeStatus + ' · 连续 ' + runtime.consecutiveManifestOk + ' 次';
      var kindLabel = runtime.manifestKind === 'master' ? '主清单' : '媒体清单';
      if (runtime.stable) {
        els.manifestObservationHint.textContent = '稳定观测：' + kindLabel + '连续 ' +
          runtime.consecutiveManifestOk + ' 次有效 200 · 最近成功 ' + formatClock(runtime.lastManifestOkAt);
      } else {
        var remaining = Math.max(0, STABLE_MANIFEST_SUCCESSES - runtime.consecutiveManifestOk);
        els.manifestObservationHint.textContent = '观测中：' + kindLabel + '还需 ' + remaining +
          ' 次有效 200 才标为稳定 · 最近成功 ' + formatClock(runtime.lastManifestOkAt);
      }
    } else {
      els.manifestObservation.textContent = runtime.lastProbeStatus !== null
        ? 'HTTP ' + runtime.lastProbeStatus + ' · 抓取失败'
        : '网络错误 · 抓取失败';
      var failureHint = '连续失败 ' + runtime.consecutiveManifestFail + ' 次 · ' + formatClock(runtime.lastProbeAt);
      if (runtime.manifestNextRetryAt !== null) {
        failureHint += ' · 退避中';
      }
      els.manifestObservationHint.textContent = failureHint;
    }

    els.metricsUpdated.textContent = '更新于 ' + formatClock(Date.now());
    renderErrorBox();

    els.btnPause.disabled = !runtime.active;
    els.btnDisconnect.disabled = !runtime.active;
    els.btnReload.disabled = !runtime.active && !els.urlInput.value.trim();
    els.btnReconnect.disabled = false;
    updateEngineBadge(runtime.engine || detectBrowserEngine());
  }

  function boot() {
    els = {
      sourceForm: document.getElementById('source-form'),
      urlInput: document.getElementById('stream-url'),
      btnPlay: document.getElementById('btn-play'),
      btnPause: document.getElementById('btn-pause'),
      btnReload: document.getElementById('btn-reload'),
      btnDisconnect: document.getElementById('btn-disconnect'),
      btnReconnect: document.getElementById('btn-reconnect'),
      video: document.getElementById('video'),
      videoEmpty: document.getElementById('video-empty'),
      videoStatusChip: document.getElementById('video-status-chip'),
      engineBadge: document.getElementById('engine-badge'),
      playbackState: document.getElementById('playback-state'),
      playbackStateHint: document.getElementById('playback-state-hint'),
      firstFrame: document.getElementById('first-frame'),
      firstFrameHint: document.getElementById('first-frame-hint'),
      bufferSeconds: document.getElementById('buffer-seconds'),
      bufferSecondsHint: document.getElementById('buffer-seconds-hint'),
      resolution: document.getElementById('resolution'),
      resolutionHint: document.getElementById('resolution-hint'),
      bitrate: document.getElementById('bitrate'),
      bitrateHint: document.getElementById('bitrate-hint'),
      mediaSequence: document.getElementById('media-sequence'),
      mediaSequenceHint: document.getElementById('media-sequence-hint'),
      discontinuityCount: document.getElementById('discontinuity-count'),
      discontinuityHint: document.getElementById('discontinuity-hint'),
      reconnectCount: document.getElementById('reconnect-count'),
      reconnectHint: document.getElementById('reconnect-hint'),
      manifestObservation: document.getElementById('manifest-observation'),
      manifestObservationHint: document.getElementById('manifest-observation-hint'),
      metricsUpdated: document.getElementById('metrics-updated'),
      errorBox: document.getElementById('error-box'),
      errorTitle: document.getElementById('error-title'),
      errorDetail: document.getElementById('error-detail'),
      retryDetail: document.getElementById('retry-detail')
    };
    runtime = createRuntime();

    els.sourceForm.addEventListener('submit', function (event) {
      event.preventDefault();
      handlePlayButton();
    });
    els.btnPause.addEventListener('click', handlePauseButton);
    els.btnReload.addEventListener('click', handleReloadButton);
    els.btnDisconnect.addEventListener('click', handleDisconnectButton);
    els.btnReconnect.addEventListener('click', handleReconnectButton);
    attachVideoEvents();

    updateEngineBadge(detectBrowserEngine());
    render();
    refreshTimer = global.setInterval(render, 500);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})(typeof globalThis !== 'undefined' ? globalThis : this);
