# pi-tools MCP

This plugin exposes fast native Rust MCP tools from `pi-tools_pi-files` and
`pi-tools_pi-browser`. Call them directly via `call_mcp_tool` without reading
schema JSON files first:

- **`pi-tools_pi-files` -> `search`** (prefer over `rg`/`grep` in
  `run_command`):
  `{ query, root, mode?: "literal"|"regex", case_sensitive?: true, context?: 0..20, include?: string[], exclude?: string[], hidden?: false, limit?: 20, cursor? }`.
  `root` is an absolute directory or single file path. Mode defaults to
  `literal`, so pass `mode: "regex"` for `|`, `^`, `$`, or `.*`.
- **`pi-tools_pi-files` -> `find`** (prefer over `fd`/`find`/`ls` in
  `run_command`):
  `{ query?, root, mode?: "fuzzy"|"glob", include?: string[], exclude?: string[], hidden?: false, limit?: 20, cursor? }`.
  Omit `query` to list files under `root`. Queries with `*` or `?` auto-select
  `glob`.
- **`pi-tools_pi-files` -> `apply_patch`** (prefer for coordinated multi-file
  patches or whenever `edit_file` reports target not found): `{ patch, root }`
  where `patch` uses `*** Begin Patch` / `*** Update File:` / `*** Add File:` /
  `*** Delete File:` / `@@` anchors / `*** End Patch` and `root` is the absolute
  repo path. Pre-validates atomically and pinpoints the exact first diverging
  line on mismatch.
- **`pi-tools_pi-browser` -> `browser`**: `{ operation, ... }` for live JS pages
  and local/Tailscale dev servers. Key operations: `navigate` (`url`,
  `snapshot: true`, `main_only`, `ignore_https_errors: true`), `snapshot`,
  `extract` (`spec`), `links`/`tables`/`metadata`,
  `click`/`fill`/`select`/`check`/`upload` (`ref`/`selector`), `wait`
  (`selector`/`text`/`ms`, `timeout_ms`), `eval` (`expression`, `timeout_ms`),
  `screenshot` (`annotate: true`, `ref`/`selector`, `full_page`), `pdf`
  (`path`), `downloads`, `route`, `actions` (`steps`), and `close`.
