'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const app = require(path.join(root, 'app.js'));

function read(file) {
  return fs.readFileSync(path.join(root, file), 'utf8');
}

test('validateStreamUrl accepts token URLs without rewriting them', () => {
  const tokenUrl = 'http://home.lan:28000/hls/channel-01.m3u8?token=abc%2F123&expires=999';
  assert.deepEqual(app.validateStreamUrl('  ' + tokenUrl + '  '), { ok: true, url: tokenUrl });
  assert.equal(app.validateStreamUrl('https://example.test/live.m3u8').ok, true);
});

test('validateStreamUrl rejects unsupported or malformed input without echoing the value', () => {
  const secret = 'javascript:alert(1)?token=secret-value';
  const result = app.validateStreamUrl(secret);
  assert.equal(result.ok, false);
  assert.equal(result.error.includes('secret-value'), false);
  assert.equal(app.validateStreamUrl('').ok, false);
  assert.equal(app.validateStreamUrl('/relative/live.m3u8').ok, false);
  assert.equal(app.validateStreamUrl('ftp://example.test/live.m3u8').ok, false);
});

test('parseAttributeList handles quoted values with commas', () => {
  const attrs = app.parseAttributeList('BANDWIDTH=3200000,CODECS="avc1.4d401f,mp4a.40.2",RESOLUTION=1280x720');
  assert.equal(attrs.BANDWIDTH, '3200000');
  assert.equal(attrs.CODECS, 'avc1.4d401f,mp4a.40.2');
  assert.equal(attrs.RESOLUTION, '1280x720');
});

test('parseManifest extracts media sequence, discontinuity tags and marker sequences', () => {
  const playlist = [
    '#EXTM3U',
    '#EXT-X-VERSION:3',
    '#EXT-X-TARGETDURATION:4',
    '#EXT-X-MEDIA-SEQUENCE:100',
    '#EXT-X-BITRATE:3200',
    '#EXT-X-DISCONTINUITY-SEQUENCE:2',
    '#EXTINF:4.0,',
    'seg100.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4.0,',
    'seg101.ts',
    '#EXTINF:4.0,',
    'seg102.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4.0,',
    'seg103.ts',
    '#EXT-X-ENDLIST'
  ].join('\n');

  const parsed = app.parseManifest(playlist);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.isMedia, true);
  assert.equal(parsed.isMaster, false);
  assert.equal(parsed.mediaSequence, 100);
  assert.equal(parsed.discontinuitySequence, 2);
  assert.equal(parsed.discontinuityCount, 2);
  assert.deepEqual(parsed.discontinuityMarkers, [101, 103]);
  assert.equal(parsed.lastDiscontinuitySequence, 103);
  assert.equal(parsed.segmentCount, 4);
  assert.equal(parsed.firstSequence, 100);
  assert.equal(parsed.lastSequence, 103);
  assert.equal(parsed.endList, true);
  assert.equal(parsed.bitrateKbps, 3200);
});

test('parseManifest handles master playlists and variant metadata', () => {
  const master = [
    '#EXTM3U',
    '#EXT-X-STREAM-INF:BANDWIDTH=3200000,AVERAGE-BANDWIDTH=2800000,RESOLUTION=1280x720,CODECS="avc1.4d401f,mp4a.40.2"',
    '720p/index.m3u8',
    '#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2"',
    '1080p/index.m3u8'
  ].join('\r\n');

  const parsed = app.parseManifest(master);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.isMaster, true);
  assert.equal(parsed.isMedia, false);
  assert.equal(parsed.variants.length, 2);
  assert.equal(parsed.variants[0].uri, '720p/index.m3u8');
  assert.equal(parsed.variants[0].bandwidth, 3200000);
  assert.deepEqual(parsed.variants[0].resolution, { width: 1280, height: 720 });
  assert.equal(parsed.variants[1].resolution.height, 1080);
  assert.equal(parsed.mediaSequence, null);
});

test('parseManifest rejects non-manifests and empty manifests', () => {
  assert.equal(app.parseManifest('<html>not hls</html>').ok, false);
  assert.equal(app.parseManifest('#EXTM3U\n#EXT-X-VERSION:3').ok, false);
});

test('parseRetryAfter supports delta-seconds, HTTP dates and invalid values', () => {
  const now = Date.UTC(2027, 0, 2, 0, 0, 0);
  const seconds = app.parseRetryAfter('2', now);
  assert.equal(seconds.present, true);
  assert.equal(seconds.mode, 'seconds');
  assert.equal(seconds.delayMs, 2000);
  assert.equal(seconds.until, now + 2000);

  const date = app.parseRetryAfter('Sat, 02 Jan 2027 00:00:07 GMT', now);
  assert.equal(date.present, true);
  assert.equal(date.mode, 'http-date');
  assert.equal(date.delayMs, 7000);

  const farFuture = app.parseRetryAfter('Sat, 03 Jan 2026 00:00:00 GMT', Date.UTC(2025, 0, 1));
  assert.equal(farFuture.delayMs, 24 * 60 * 60 * 1000);

  const invalid = app.parseRetryAfter('soon', now);
  assert.equal(invalid.present, true);
  assert.equal(invalid.mode, 'invalid');
  assert.equal(invalid.delayMs, null);

  assert.equal(app.parseRetryAfter(null, now).present, false);
});

test('computeRetryDelayMs applies exponential backoff and honors Retry-After', () => {
  assert.equal(app.computeRetryDelayMs(1, null), 1000);
  assert.equal(app.computeRetryDelayMs(2, null), 2000);
  assert.equal(app.computeRetryDelayMs(3, null), 4000);
  assert.equal(app.computeRetryDelayMs(20, null), 30000);
  assert.equal(app.computeRetryDelayMs(1, 5000), 5000);
  assert.equal(app.computeRetryDelayMs(3, 1000), 4000);
});

test('computeBufferedAhead returns the contiguous range ahead of currentTime', () => {
  const ranges = {
    length: 2,
    start: (index) => [0, 8][index],
    end: (index) => [5, 14][index]
  };
  assert.equal(app.computeBufferedAhead({ currentTime: 10, buffered: ranges }), 4);
  assert.equal(app.computeBufferedAhead({ currentTime: 6, buffered: ranges }), 0);
  assert.equal(app.computeBufferedAhead({ currentTime: 0, buffered: ranges }), 5);
  assert.equal(app.computeBufferedAhead({ currentTime: 0, buffered: { length: 0 } }), 0);
  assert.equal(app.computeBufferedAhead(null), 0);
});

test('formatting helpers produce stable display strings', () => {
  assert.equal(app.formatFirstFrame(null), '—');
  assert.equal(app.formatFirstFrame(842), '842 ms');
  assert.equal(app.formatFirstFrame(1250), '1.25 s');
  assert.equal(app.formatBufferSeconds(3.14159), '3.1 s');
  assert.equal(app.formatBitrate(3200000), '3.20 Mbps');
  assert.equal(app.formatBitrate(128000), '128 kbps');
  assert.equal(app.formatResolution(1280, 720), '1280×720');
  assert.equal(app.formatResolution(0, 0), '—');
  assert.equal(app.formatRetryAfterInfo({ present: true, raw: '2', mode: 'seconds', delayMs: 2000 }), '2 秒（2000 ms）');
  assert.equal(app.formatRetryAfterInfo(null), '未提供或跨域未暴露');
});

test('isManifestStable never treats one or two 200 responses as stable', () => {
  assert.equal(app.isManifestStable(0), false);
  assert.equal(app.isManifestStable(1), false);
  assert.equal(app.isManifestStable(2), false);
  assert.equal(app.isManifestStable(3), true);
  assert.equal(app.isManifestStable(5), true);
});

test('discontinuity tracker counts unique markers across sliding windows', () => {
  const tracker = app.createDiscontinuityTracker();
  const first = app.parseManifest([
    '#EXTM3U',
    '#EXT-X-MEDIA-SEQUENCE:100',
    '#EXTINF:4,',
    'seg100.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4,',
    'seg101.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4,',
    'seg102.ts'
  ].join('\n'));
  app.updateDiscontinuityTracker(tracker, first, 1000);
  assert.equal(tracker.windowCount, 2);
  assert.equal(tracker.total, 2);
  assert.equal(tracker.lastMarker.sequence, 102);
  assert.equal(tracker.lastMarker.observedAt, 1000);

  const second = app.parseManifest([
    '#EXTM3U',
    '#EXT-X-MEDIA-SEQUENCE:101',
    '#EXTINF:4,',
    'seg101.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4,',
    'seg102.ts',
    '#EXT-X-DISCONTINUITY',
    '#EXTINF:4,',
    'seg103.ts'
  ].join('\n'));
  app.updateDiscontinuityTracker(tracker, second, 2000);
  assert.equal(tracker.windowCount, 2);
  assert.equal(tracker.total, 3);
  assert.equal(tracker.lastMarker.sequence, 103);
  assert.equal(tracker.lastMarker.observedAt, 2000);

  const third = app.parseManifest([
    '#EXTM3U',
    '#EXT-X-MEDIA-SEQUENCE:102',
    '#EXT-X-DISCONTINUITY-SEQUENCE:3',
    '#EXTINF:4,',
    'seg102.ts',
    '#EXTINF:4,',
    'seg103.ts'
  ].join('\n'));
  app.updateDiscontinuityTracker(tracker, third, 3000);
  assert.equal(tracker.windowCount, 0);
  assert.equal(tracker.total, 3);
  assert.equal(tracker.lastMarker.sequence, 103);
  assert.equal(tracker.lastDiscontinuitySequence, 3);
});

test('readHeaderFromNetworkDetails reads Response-like and XHR-like objects', () => {
  assert.equal(app.readHeaderFromNetworkDetails({
    headers: { get: (name) => name === 'Retry-After' ? '3' : null }
  }, 'Retry-After'), '3');
  assert.equal(app.readHeaderFromNetworkDetails({
    getResponseHeader: (name) => name === 'Retry-After' ? '7' : null
  }, 'Retry-After'), '7');
  assert.equal(app.readHeaderFromNetworkDetails(null, 'Retry-After'), null);
});

test('static page uses local assets only and has no external CDN dependency', () => {
  const html = read('index.html');
  assert.match(html, /vendor\/hls\.min\.js/);
  assert.match(html, /app\.js/);
  assert.match(html, /styles\.css/);
  assert.match(html, /rel="icon" href="data:,"/);

  const resourceAttributes = Array.from(html.matchAll(/\b(?:src|href)="([^"]+)"/g)).map((match) => match[1]);
  for (const resource of resourceAttributes) {
    assert.equal(/^https?:\/\//i.test(resource), false, 'unexpected external resource: ' + resource);
    assert.equal(resource.startsWith('//'), false, 'unexpected protocol-relative resource: ' + resource);
  }
});

test('browser script avoids persistence, telemetry and console logging', () => {
  const source = read('app.js');
  assert.equal(/\bconsole\s*\./.test(source), false);
  assert.equal(/localStorage/.test(source), false);
  assert.equal(/sessionStorage/.test(source), false);
  assert.equal(/indexedDB/.test(source), false);
  assert.equal(/document\.cookie/.test(source), false);
  assert.equal(/sendBeacon/.test(source), false);
  assert.equal(/WebSocket/.test(source), false);
  assert.equal(/global\.fetch\(/.test(source), true);
  assert.equal((source.match(/global\.fetch\(/g) || []).length, 1);
  assert.match(source, /global\.fetch\(runtime\.sessionUrl,/);
});

test('vendored hls.js version and license are recorded', () => {
  const Hls = require(path.join(root, 'vendor', 'hls.min.js'));
  assert.equal(Hls.version, '1.7.5');
  const license = read('vendor/hls.js.LICENSE.txt');
  assert.match(license, /Apache License, Version 2\.0/);
  assert.match(license, /Dailymotion/);
  const notice = read('vendor/README.md');
  assert.match(notice, /1\.7\.5/);
  assert.match(notice, /Apache-2\.0/);
  assert.match(notice, /registry\.npmjs\.org\/hls\.js\/-\/hls\.js-1\.7\.5\.tgz/);
});

test('README documents startup, browser support and verification limits', () => {
  const readme = read('README.md');
  assert.match(readme, /python3 -m http\.server/);
  assert.match(readme, /hls\.js/);
  assert.match(readme, /Safari/);
  assert.match(readme, /Retry-After/);
  assert.match(readme, /Access-Control-Expose-Headers/);
  assert.match(readme, /真实电视/);
  assert.match(readme, /node tests\/run-tests\.cjs/);
});
