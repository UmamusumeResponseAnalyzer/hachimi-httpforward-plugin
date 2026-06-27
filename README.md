# hachimi-httpforward-plugin

Hachimi-Edge V3 plugin that forwards game HTTP request/response bodies to URA.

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
