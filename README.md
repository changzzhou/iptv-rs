# iptv-rs

Rust rewrite of the iptv-api deployment on the fnOS NAS: multi-source aggregation,
automatic source failover, jitter-buffered HLS relay, channel/source catalog, probing.

- Goal: single binary replacing iptv-api + nginx-rtmp + local patches, TV-facing URLs unchanged
  (`http://home.lan:28000/hls/m3u`, `/m3u`, `/epg/epg.gz`, `/logo/*`, ...).
- Status: M1 (design / feature parity inventory)
- Design doc: `DESIGN.md`
