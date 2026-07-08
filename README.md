# hachimi-httpforward-plugin

Hachimi-Edge V3 plugin that forwards game HTTP request/response bodies to URA,
tagged with the originating game URL.

Both request and response bodies carry the game URL to URA as an
`X-Hachimi-Game-Url` header, plus the game's own request headers under an
`X-Hachimi-` prefix (e.g. `X-Hachimi-SID`, `X-Hachimi-ViewerID`). Hop-by-hop /
content-length / content-type headers are dropped. URLs and headers are
threaded through by hooking the `Cute.Http` layer (the only place that carries
both the URL and the raw byte arrays):

- `WWWRequest.Post(this, url, postData, headers)` records the URL and the
  request `headers` dictionary, and matches the parked request body from
  `HttpHelper.CompressRequest`. The request is forwarded here; the
  (url, headers) pair is queued for the matching response.
- `HttpHelper.DecompressResponse(byte[])` pops the oldest queued
  (url, headers) in FIFO order (Cute.Http's task queue is serial, so request
  and response strictly alternate) and forwards the decompressed body,
  carrying the matching request's headers.

URL/header threading is fail-fast: if a body can't be matched to a URL (map
eviction, unhooked code path, etc.) the body is dropped rather than forwarded
without a tag, and a warning is logged once per drop reason. This keeps URA
from ever receiving a misattributed or untagged body.

The plugin reads optional notifier settings from Hachimi-Edge's base directory
`<game root>/hachimi/httpforward.json`. The plugin menu can edit this file. If
that file is absent, it falls back to `<game root>/hachimi/config.json` for
compatibility with the old notifier field names:

```json
{
  "notifier_host": "http://127.0.0.1:4693",
  "notifier_timeout_ms": 100
}
```

Defaults are shown above. `notifier_host` should not end with `/`.
Plugin menu edits are saved immediately when valid. Runtime forwarding settings
are applied after typing stops or the menu closes, then affect newly forwarded
requests without restarting the game. External file edits are read on plugin
startup.

Debug builds let the forwarder use environment proxy settings and the Windows
system proxy. Release builds explicitly disable proxy use.
