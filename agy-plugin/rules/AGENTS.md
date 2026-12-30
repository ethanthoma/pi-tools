# pi-tools MCP

This plugin exposes fast native Rust MCP tools from `pi-files` and `pi-browser`:

- **`search` and `find` (`pi-files`):** Prefer these over spawning `rg`, `grep`,
  or `fd` through `run_command`. Always pass the absolute workspace directory
  (or single file path for `search`) as `root`.
- **`apply_patch` (`pi-files`):** Use for atomic multi-file or multi-hunk
  Codex-style patches (`*** Begin Patch ... *** End Patch`) with `root` set to
  the absolute repository path.
- **`browser` (`pi-browser`):** Use for JS-rendered pages, local or Tailscale
  dev servers (`ignore_https_errors: true` for self-signed HTTPS certificates),
  isolated-world Markdown/`main_only` snapshots, structured `extract` / `links`
  / `tables` / `metadata`, element-clipped or Set-of-Mark annotated
  `screenshot`, `pdf`, `downloads`, and `route` request interception. Call
  `close` when finished.
