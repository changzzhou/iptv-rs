# Vendored hls.js

- Package: `hls.js`
- Version: `1.7.5`
- License: `Apache-2.0` (full license text in `hls.js.LICENSE.txt`)
- Upstream: <https://github.com/video-dev/hls.js>
- Source tarball: <https://registry.npmjs.org/hls.js/-/hls.js-1.7.5.tgz>
- File: `hls.min.js` copied from the package's `dist/hls.min.js`

## Integrity

| File | SHA-256 |
| --- | --- |
| `hls.min.js` | `99a4302fc2142d36c221ab34a88a0804efe1f4670b4420da8e2a712f4f77d85a` |
| `hls.js.LICENSE.txt` | `ca8773cf798c7ed997d4dd7c8e23c348699f8d5b7462636694cc14de6cda12db` |

## Why this is vendored

The verifier must run as a static page without an npm build and without depending on a public CDN. The page loads this local file for Chrome/Edge/Firefox and uses Safari/iOS native HLS instead of hls.js.

`app.js` constructs `Hls` with `debug: false` so hls.js does not write request URLs (which may contain tokens) to the browser console. Do not enable debug logging when using tokenized URLs.

## Updating

1. Pin a new exact hls.js release and verify its package license.
2. Replace `hls.min.js` and `hls.js.LICENSE.txt` from the release tarball.
3. Update the version and hashes in this file and the version assertion in `tests/run-tests.cjs`.
4. Run `node --check app.js` and `node tests/run-tests.cjs`.
