# pi-tools MCP

This plugin exposes fast native Rust MCP tools from `pi-tools_pi-files`,
`pi-tools_pi-browser`, `pi-tools_pi-monitor`, and `pi-tools_pi-image`. Call them
directly via `call_mcp_tool` without reading schema JSON files first:

- **`pi-tools_pi-files` -> `search`** (prefer over `rg`/`grep` in `run_command`,
  as bare shell `rg`/`grep` is blocked by the PreToolUse hook):
  `{ query, root, mode?: "literal"|"regex", case_sensitive?: true, context?: 0..20, include?: string[], exclude?: string[], hidden?: false, limit?: 20, cursor? }`.
  `root` is an absolute directory or single file path. Mode defaults to
  `literal`, so pass `mode: "regex"` for `|`, `^`, `$`, or `.*`.
- **`pi-tools_pi-files` -> `find`** (prefer over `fd`/`find` in `run_command`):
  `{ query?, root, mode?: "fuzzy"|"glob", include?: string[], exclude?: string[], hidden?: false, limit?: 20, cursor? }`.
  Omit `query` to list files under `root`. Queries with `*` or `?` auto-select
  `glob`.
- **`pi-tools_pi-files` -> `apply_patch`** (prefer for coordinated multi-file
  patches or whenever `edit_file` reports target not found): `{ patch, root }`
  where `patch` uses `*** Begin Patch` / `*** Update File:` / `*** Add File:` /
  `*** Delete File:` / `@@` anchors / `*** End Patch` and `root` is the absolute
  repo path. Pre-validates atomically and pinpoints the exact first diverging
  line on mismatch.
- **`pi-tools_pi-monitor` -> `monitor`** (prefer over `manage_task` status
  polling for builds, test runs, and dev servers): `{ operation, ... }`.
  Operations: `run` (`command`, `cwd?`, `yield_ms?`, `timeout_seconds?`,
  `service?`,
  `conditions?: [{ id, kind: "ready"|"failure", pattern, mode?, stream?, reset? }]`),
  `wait` (`id`, `timeout_ms?`, `after_sequence?`,
  `until?: "any_event"|"ready"|"failure"|"completed"`, `tail_bytes?`), `status`
  (`id`, `tail_bytes?`), `read_log` (`id`, `offset?`, `max_bytes?`, `tail?`),
  `cancel` (`id`), and `list`.
- **`pi-tools_pi-image` -> `image`** (prefer over `nix-shell -p imagemagick`,
  `ffmpeg` crop, or PIL scripts for inspecting, cropping, diffing, or preparing
  images): `{ operation, ... }`. Operations: `info` (`path`), `crop` (`path`,
  `x`, `y`, `width`, `height`, `normalized?`, `scale?`, `filter?`, `output?`,
  `inline?`), `resize` (`path`, `width?`, `height?`, `fit?`, `filter?`,
  `output`, `inline?`), `diff` (`path_a`, `path_b`, `amplify?`, `threshold?`,
  `side_by_side?`, `output?`, `inline?`), `grid` (`paths`, `columns?`,
  `padding?`, `background?`, `cell_width?`, `cell_height?`, `output?`,
  `inline?`), `remove_bg` (`path`, `tolerance?`, `color?`, `trim?`, `pad?`,
  `size?`, `output`, `inline?`), and `sample` (`path`, `points?`, `region?`).
- **`pi-tools_pi-browser` -> `browser`**: `{ operation, ... }` for live JS pages
  and local/Tailscale dev servers. Key operations: `navigate` (`url`,
  `snapshot: true`, `main_only`, `ignore_https_errors: true`), `snapshot`,
  `extract` (`spec`), `links`/`tables`/`metadata`,
  `click`/`fill`/`select`/`check`/`upload` (`ref`/`selector`), `wait`
  (`selector`/`text`/`ms`, `timeout_ms`), `eval` (`expression`, `timeout_ms`),
  `screenshot` (`annotate: true`, `ref`/`selector`, `full_page`), `pdf`
  (`path`), `downloads`, `route`, `actions` (`steps`), and `close`.
