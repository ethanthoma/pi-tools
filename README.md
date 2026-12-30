# pi-tools

[![npm version](https://img.shields.io/npm/v/%40ethanthoma%2Fpi-tools?style=flat-square&labelColor=0f111a&color=277dff)](https://www.npmjs.com/package/@ethanthoma/pi-tools)
[![npm downloads](https://img.shields.io/npm/dm/%40ethanthoma%2Fpi-tools?style=flat-square&labelColor=0f111a&color=00ae6b)](https://www.npmjs.com/package/@ethanthoma/pi-tools)
[![ci](https://img.shields.io/github/actions/workflow/status/ethanthoma/pi-tools/ci.yml?branch=main&style=flat-square&labelColor=0f111a&color=00a1b4)](https://github.com/ethanthoma/pi-tools/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-875afb?style=flat-square&labelColor=0f111a)](./LICENSE-MIT)

Fast native Rust tools and thin JSDoc-typed JavaScript extensions for the Pi
coding agent, backed by persistent NDJSON workers:

- **`read` / `edit` / `find` / `search` (`index.js`):** Uncapped zero-copy
  `mmap` reads and exact-revision line edits (never silently rebases stale
  edits), parallel `inotify`-cached fuzzy/glob `find`, and all-core SIMD
  parallel `search` with a bounded reorder frontier.
- **`monitor` (`monitor.js`):** Durable, event-driven command supervision with
  literal/regex readiness and failure conditions, coalesced follow-up wakeups,
  and reload/crash recovery.
- **`browser` (`browser.js`):** Headless Chromium over Chrome DevTools Protocol
  (CDP) with isolated-world Markdown/`main_only` snapshots, accessibility refs
  (`e1`, `e2`...) across main documents and cross-origin iframes, element and
  Set-of-Mark annotated screenshots, PDF export, download capture, `Fetch`
  request routing (`block`/`mock`/`headers`), declarative JSON `extract`,
  `links`/`tables`/`metadata`, settled SPA waits, click hit-testing, action
  DOM/network deltas, form controls (`fill`/`select`/`check`/`upload`),
  `cookies`, `secret_env` redaction, compound `actions`, `network_body`, 1/f
  pink-noise + minimum-jerk kinematics (cursor, typing, and wheel scrolling),
  tabs, adblock, auto-dismissing dialogs, and idle reaping.

## Install

### npm

```sh
pi install npm:@ethanthoma/pi-tools
```

The npm package compiles its worker binaries locally with Cargo. Install a
current Rust toolchain and a C compiler first. If your npm policy blocks install
scripts, run `npm run build` in the installed package directory, then reload Pi.

### Nix flake

Add `github:ethanthoma/pi-tools` to your `flake.nix` and wire the extensions
from `inputs.pi-tools.packages.${system}.default/share/pi-files/` (`index.js`,
`monitor.js`, `browser.js`). Run `/reload` in existing Pi sessions.

### Antigravity (`agy`) plugin

`pi-files --mcp` (`search`, `find`, `apply_patch`) and `pi-browser --mcp`
(`browser`) speak MCP stdio JSON-RPC 2.0 directly. The Nix package also emits a
native `agy` plugin at `$out/share/agy-plugin/` (`plugin.json`,
`mcp_config.json`, `rules/AGENTS.md`) that can be symlinked to
`~/.gemini/config/plugins/pi-tools`.

## Usage

### Files & discovery

```javascript
const file = await tools.read({ path: "src/main.rs", offset: 1, limit: 100 });
await tools.edit({
  operation: "edit",
  path: "src/main.rs",
  revision: file.revision,
  changes: [{ operation: "replace", start_line: 10, end_line: 12, content: "// updated\n" }],
});

const paths = await tools.find({ query: "monitor" });
const hits = await tools.search({ query: "Journal", context: 2 });
```

### Command monitor

```javascript
await tools.monitor({
  operation: "run",
  service: true,
  command: "./server --foreground",
  yield_ms: 0,
  conditions: [
    { id: "ready", kind: "ready", pattern: "listening on", stream: "stdout" },
    { id: "err", kind: "failure", pattern: "ERROR", reset: "RECOVERED" },
  ],
});
```

Jobs survive reloads, session switches, and Pi crashes. When Pi is busy, the
monitor delivers unread events after the current turn's tool results, before the
next model request. Use `monitor_control` for `list`, `status`, `read`,
`events`, `cancel`, `forget` and `prune`. Only `monitor` starts commands.
Reading events acknowledges them after a successful tool result. Idle sessions
receive unread events as a follow-up.

The supervisor queues commands when all eight execution slots are busy.
Persistent servers can use two separate slots with `service: true`. Waiting
sessions rotate after each dispatch. Within a session, jobs start in queue
order. Queue position can change when other sessions submit work. Queued jobs
can be cancelled before launch. The execution timeout starts at launch. A
supervisor killed while waiting is not restarted. Check status to recover its
interrupted outcome. Listing jobs reports each pool's running and queued counts.
Nested bash calls share a 15-second foreground deadline in codemode. Use monitor
for longer waits. Partial results list successful file calls, which are not
rolled back by later failures.

Use `list` for jobs and global capacity. Completed, delivered jobs roll off a
global FIFO ring buffer (up to 1024 retained globally, 128 per session, and 256
MiB of logs) automatically — including from active sessions — while running jobs
and unacknowledged results stay protected. Individual job logs roll through a
two-segment 8 MiB ring buffer on disk instead of terminating chatty commands.

### Browser (CDP)

```javascript
const page = await tools.browser({
  operation: "navigate",
  url: "https://example.com",
  snapshot: true,
  main_only: true,
});
await tools.browser({
  operation: "actions",
  steps: [
    { operation: "fill", ref: "e1", text: "query" },
    { operation: "click", ref: "e2" },
    { operation: "extract", spec: { title: "h1", links: { selector: "a", all: true, attr: "href", absolute: true } } },
  ],
});
await tools.browser({ operation: "close" });
```

Launches headless Chromium on demand with a scrubbed environment (or attaches to
an existing Chrome via `cdp_url`), blocks `file://` URLs by default, supports
`secret_env` credential injection with output redaction, blocks common
ad/tracker domains (`block_ads: true`), auto-dismisses JS dialogs
(`auto_dismiss_dialogs: true`), reaps idle browser processes automatically, and
supports optional persistent profiles (`profile_dir`).

## License

Dual-licensed under [MIT](./LICENSE-MIT) or [Apache-2.0](./LICENSE-APACHE).
