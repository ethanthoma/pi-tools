import { homedir } from "node:os";
import { resolve } from "node:path";
import { Type } from "typebox";
import { Worker } from "./worker.js";

/**
 * @param {string} cwd
 * @param {string} raw
 * @returns {string}
 */
function resolve_upload_path(cwd, raw) {
	const cleaned = raw.startsWith("@") ? raw.slice(1) : raw;
	return resolve(
		cwd,
		cleaned.startsWith("~/") ? resolve(homedir(), cleaned.slice(2)) : cleaned,
	);
}

const nix_bin = "@piFiles@/bin/pi-browser";
const binary =
	process.env.PI_BROWSER_BIN ??
	(nix_bin.startsWith("/")
		? nix_bin
		: new URL("target/release/pi-browser", import.meta.url).pathname);
const nix_chromium = "@chromium@";
const chromium =
	process.env.PI_BROWSER_CHROMIUM ??
	(nix_chromium.startsWith("/") ? nix_chromium : "chromium");
const worker = new Worker(binary, { args: [] });

const snapshot_schema = Type.Object({
	kind: Type.Literal("snapshot"),
	url: Type.String(),
	title: Type.String(),
	format: Type.Optional(Type.String()),
	main_only: Type.Optional(Type.Boolean()),
	ref_count: Type.Integer(),
	text: Type.String(),
	truncated: Type.Boolean(),
});

const output_schema = Type.Union([
	Type.Object({
		kind: Type.Literal("navigated"),
		url: Type.String(),
		title: Type.String(),
		dialogs: Type.Array(Type.Unknown()),
		snapshot: Type.Optional(snapshot_schema),
	}),
	snapshot_schema,
	Type.Object({
		kind: Type.Literal("extracted"),
		url: Type.String(),
		data: Type.Unknown(),
	}),
	Type.Object({
		kind: Type.Literal("links"),
		url: Type.String(),
		links: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("tables"),
		url: Type.String(),
		tables: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("metadata"),
		metadata: Type.Unknown(),
	}),
	Type.Object({
		kind: Type.Union([
			Type.Literal("clicked"),
			Type.Literal("back"),
			Type.Literal("forward"),
			Type.Literal("reloaded"),
		]),
		url: Type.String(),
		title: Type.String(),
		x: Type.Optional(Type.Number()),
		y: Type.Optional(Type.Number()),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("hovered"),
		x: Type.Number(),
		y: Type.Number(),
	}),
	Type.Object({
		kind: Type.Union([Type.Literal("typed"), Type.Literal("filled")]),
		length: Type.Integer(),
		submitted: Type.Boolean(),
		redacted: Type.Optional(Type.Boolean()),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("selected"),
		value: Type.String(),
		label: Type.String(),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("checked"),
		checked: Type.Boolean(),
		changed: Type.Boolean(),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("key_pressed"),
		key: Type.String(),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("scrolled"),
		x: Type.Optional(Type.Number()),
		y: Type.Optional(Type.Number()),
		delta_x: Type.Number(),
		delta_y: Type.Number(),
		steps: Type.Optional(Type.Integer()),
	}),
	Type.Object({
		kind: Type.Literal("waited"),
		ms: Type.Optional(Type.Integer()),
		selector: Type.Optional(Type.String()),
		text: Type.Optional(Type.String()),
	}),
	Type.Object({ kind: Type.Literal("evaluated"), value: Type.Unknown() }),
	Type.Object({
		kind: Type.Literal("screenshot"),
		mimeType: Type.String(),
		data: Type.String(),
		annotated: Type.Optional(Type.Integer()),
		annotations: Type.Optional(Type.Array(Type.Unknown())),
	}),
	Type.Object({
		kind: Type.Literal("pdf"),
		path: Type.String(),
		bytes: Type.Integer(),
	}),
	Type.Object({
		kind: Type.Literal("downloads"),
		downloads: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("routes"),
		action: Type.String(),
		count: Type.Optional(Type.Integer()),
		url_pattern: Type.Optional(Type.String()),
		mode: Type.Optional(Type.String()),
		routes: Type.Optional(Type.Array(Type.Unknown())),
	}),
	Type.Object({
		kind: Type.Union([Type.Literal("console"), Type.Literal("network")]),
		entries: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("network_body"),
		request_id: Type.String(),
		base64_encoded: Type.Boolean(),
		body: Type.String(),
		truncated: Type.Boolean(),
	}),
	Type.Object({
		kind: Type.Literal("cookies"),
		action: Type.String(),
		cookies: Type.Optional(Type.Array(Type.Unknown())),
		count: Type.Optional(Type.Integer()),
		name: Type.Optional(Type.String()),
	}),
	Type.Object({
		kind: Type.Literal("uploaded"),
		count: Type.Integer(),
		files: Type.Array(Type.String()),
		changes: Type.Optional(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("dialog_handled"),
		accept: Type.Boolean(),
	}),
	Type.Object({ kind: Type.Literal("tabs"), tabs: Type.Array(Type.Unknown()) }),
	Type.Object({
		kind: Type.Literal("switched_tab"),
		target_id: Type.String(),
		url: Type.String(),
		title: Type.String(),
	}),
	Type.Object({ kind: Type.Literal("closed_tab"), target_id: Type.String() }),
	Type.Object({
		kind: Type.Literal("frames"),
		frames: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("viewport"),
		width: Type.Integer(),
		height: Type.Integer(),
		mobile: Type.Boolean(),
	}),
	Type.Object({
		kind: Type.Literal("actions"),
		completed: Type.Integer(),
		steps: Type.Array(Type.Unknown()),
		result: Type.Unknown(),
	}),
	Type.Object({ kind: Type.Literal("closed") }),
	Type.Object({
		kind: Type.Literal("error"),
		error: Type.String(),
		message: Type.String(),
	}),
]);

/**
 * @param {any} value
 */
function format_browser_output(value) {
	if (value.kind === "screenshot") {
		/** @type {any[]} */
		const content = [];
		if (typeof value.annotated === "number") {
			content.push({
				type: /** @type {"text"} */ ("text"),
				text: `Annotated ${value.annotated} interactive refs on screenshot.`,
			});
		}
		content.push({
			type: /** @type {"image"} */ ("image"),
			data: value.data,
			mimeType: value.mimeType,
		});
		return {
			content,
			details: {
				kind: "screenshot",
				mimeType: value.mimeType,
				...(typeof value.annotated === "number"
					? { annotated: value.annotated }
					: {}),
			},
			structuredContent: value,
			isError: false,
		};
	}
	if (value.kind === "actions" && value.result?.kind === "screenshot") {
		return {
			content: [
				{
					type: /** @type {"text"} */ ("text"),
					text: `Completed ${value.completed} actions.`,
				},
				{
					type: /** @type {"image"} */ ("image"),
					data: value.result.data,
					mimeType: value.result.mimeType,
				},
			],
			details: {
				kind: "actions",
				completed: value.completed,
				steps: value.steps,
			},
			structuredContent: value,
			isError: false,
		};
	}
	let text;
	if (value.kind === "snapshot") {
		text = `${value.text}${value.truncated ? "\n\n[truncated]" : ""}`;
	} else if (value.kind === "navigated" && value.snapshot) {
		text = `${value.snapshot.text}${value.snapshot.truncated ? "\n\n[truncated]" : ""}`;
	} else if (value.kind === "actions" && value.result?.kind === "snapshot") {
		text = `Completed ${value.completed} actions.\n\n${value.result.text}${value.result.truncated ? "\n\n[truncated]" : ""}`;
	} else {
		text = JSON.stringify(value, null, 2);
	}
	return {
		content: [{ type: /** @type {"text"} */ ("text"), text }],
		details: value,
		structuredContent: value,
		isError: false,
	};
}

/** @param {import("@earendil-works/pi-coding-agent").ExtensionAPI} pi */
export default function register_browser(pi) {
	pi.registerTool({
		name: "browser",
		outputSchema: output_schema,
		label: "Browser",
		description:
			"Control headless Chromium over Chrome DevTools Protocol (CDP) with isolated-world Markdown/main_only snapshots, accessibility refs (e1, e2...) across main page and cross-origin iframes, element and Set-of-Mark annotated screenshots, PDF export, downloads, Fetch request routing (block/mock/headers), declarative JSON extract, links/tables/metadata, settled SPA waits, click hit-testing, action DOM/network deltas, form controls (fill/select/check/upload), cookies, secret_env redaction, compound actions, network response bodies, tabs, and iframes.",
		promptSnippet:
			"Browse, scrape structured data, and interact with JS-rendered pages over CDP",
		promptGuidelines: [
			"Pass snapshot: true (and main_only: true for articles/docs) on navigate to load and read a page in a single call, or use actions to batch multi-step flows (fill, select, click, wait, snapshot/extract).",
			"Use extract with a CSS selector JSON spec, or links/tables/metadata, instead of dumping raw HTML or multi-turn eval loops. Use screenshot with annotate: true (or ref/selector clip) for visual or icon-only UIs.",
			"Interactive actions (click, fill, type, select, check, upload, press_key) automatically return compact DOM and network changes when the page mutates, so skip redundant snapshot calls when changes already confirm the result.",
			"Use secret_env (naming an environment variable) on fill/type instead of putting passwords or tokens in text. Use route for request blocking/mocking/headers, downloads to collect saved files, pdf to export pages, network + network_body to inspect failing API responses, and call close when finished.",
		],
		parameters: Type.Object({
			operation: Type.Union(
				[
					Type.Literal("navigate"),
					Type.Literal("snapshot"),
					Type.Literal("extract"),
					Type.Literal("links"),
					Type.Literal("tables"),
					Type.Literal("metadata"),
					Type.Literal("click"),
					Type.Literal("hover"),
					Type.Literal("type"),
					Type.Literal("fill"),
					Type.Literal("select"),
					Type.Literal("check"),
					Type.Literal("press_key"),
					Type.Literal("scroll"),
					Type.Literal("wait"),
					Type.Literal("eval"),
					Type.Literal("screenshot"),
					Type.Literal("pdf"),
					Type.Literal("downloads"),
					Type.Literal("route"),
					Type.Literal("console"),
					Type.Literal("network"),
					Type.Literal("network_body"),
					Type.Literal("cookies"),
					Type.Literal("upload"),
					Type.Literal("dialog"),
					Type.Literal("tabs"),
					Type.Literal("new_tab"),
					Type.Literal("switch_tab"),
					Type.Literal("close_tab"),
					Type.Literal("back"),
					Type.Literal("forward"),
					Type.Literal("reload"),
					Type.Literal("viewport"),
					Type.Literal("frames"),
					Type.Literal("actions"),
					Type.Literal("close"),
				],
				{
					description:
						"Browser operation. navigate: url, wait_ms, wait_until (settled|load|domcontentloaded|none), snapshot, format (markdown|text), main_only, max_chars, cdp_url, profile_dir, block_ads, auto_dismiss_dialogs, humanize, enable_console, allow_file, block_private_networks, allowed_origins, ignore_https_errors. snapshot: format, main_only, include_images, max_chars. extract: spec (selector JSON). links/tables: limit. click: ref/selector, force, observe. hover: ref/selector. type/fill: ref/selector, text or secret_env, submit, observe. select: ref/selector, value or label, observe. check: ref/selector, checked, force, observe. upload: ref/selector, files, observe. press_key: key, observe. scroll: ref/selector (optional container), delta_x, delta_y. wait: selector, text, ms, timeout_ms. eval: expression, timeout_ms. screenshot: full_page, ref/selector (clip), annotate (Set-of-Mark overlays). pdf: path, landscape, print_background, scale, page_ranges. downloads: wait_ms, clear. route: action (add|list|clear), url_pattern, mode (block|mock|headers), status, body, content_type, headers. console/network: clear. network_body: request_id, max_bytes. cookies: action (get|set|delete|clear), urls, cookies, name, url, domain, path. dialog: accept, prompt_text. new_tab: url. switch_tab/close_tab: target_id. reload: ignore_cache. viewport: width, height, mobile. actions: steps (array of browser request objects). metadata/tabs/back/forward/frames/close: no fields.",
				},
			),
			url: Type.Optional(Type.String({ maxLength: 4096 })),
			wait_ms: Type.Optional(Type.Integer({ minimum: 0, maximum: 30000 })),
			wait_until: Type.Optional(
				Type.Union([
					Type.Literal("settled"),
					Type.Literal("load"),
					Type.Literal("domcontentloaded"),
					Type.Literal("none"),
				]),
			),
			snapshot: Type.Optional(Type.Boolean()),
			format: Type.Optional(
				Type.Union([Type.Literal("markdown"), Type.Literal("text")]),
			),
			main_only: Type.Optional(Type.Boolean()),
			include_images: Type.Optional(Type.Boolean()),
			cdp_url: Type.Optional(
				Type.String({
					description:
						"Optional existing Chrome DevTools URL (e.g. http://127.0.0.1:9222)",
				}),
			),
			profile_dir: Type.Optional(
				Type.String({
					description:
						"Optional persistent Chromium profile directory (defaults to temporary profile)",
				}),
			),
			block_ads: Type.Optional(Type.Boolean()),
			auto_dismiss_dialogs: Type.Optional(Type.Boolean()),
			humanize: Type.Optional(Type.Boolean()),
			enable_console: Type.Optional(Type.Boolean()),
			allow_file: Type.Optional(Type.Boolean()),
			block_private_networks: Type.Optional(Type.Boolean()),
			allowed_origins: Type.Optional(
				Type.Array(Type.String({ maxLength: 512 }), { maxItems: 64 }),
			),
			ignore_https_errors: Type.Optional(
				Type.Boolean({
					description:
						"Ignore TLS certificate errors (useful for self-signed or local/Tailscale HTTPS servers)",
				}),
			),
			max_chars: Type.Optional(Type.Integer({ minimum: 256, maximum: 32000 })),
			max_bytes: Type.Optional(Type.Integer({ minimum: 256, maximum: 65536 })),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 1000 })),
			spec: Type.Optional(
				Type.Unknown({
					description:
						"Declarative CSS selector JSON spec for extract (e.g. { title: 'h1', items: { selector: '.item', all: true, fields: { name: 'h2', href: { selector: 'a', attr: 'href', absolute: true } } } })",
				}),
			),
			ref: Type.Optional(
				Type.String({
					description: "Accessibility-tree ref from snapshot (e.g. e1)",
				}),
			),
			selector: Type.Optional(Type.String({ maxLength: 1024 })),
			text: Type.Optional(Type.String({ maxLength: 8192 })),
			secret_env: Type.Optional(
				Type.String({
					maxLength: 256,
					description:
						"Environment variable name containing a secret to type without exposing it in context",
				}),
			),
			value: Type.Optional(Type.String({ maxLength: 1024 })),
			label: Type.Optional(Type.String({ maxLength: 1024 })),
			checked: Type.Optional(Type.Boolean()),
			force: Type.Optional(Type.Boolean()),
			observe: Type.Optional(Type.Boolean()),
			submit: Type.Optional(Type.Boolean()),
			key: Type.Optional(Type.String({ maxLength: 64 })),
			ignore_cache: Type.Optional(Type.Boolean()),
			width: Type.Optional(Type.Integer({ minimum: 320, maximum: 3840 })),
			height: Type.Optional(Type.Integer({ minimum: 240, maximum: 2160 })),
			mobile: Type.Optional(Type.Boolean()),
			delta_x: Type.Optional(Type.Number()),
			delta_y: Type.Optional(Type.Number()),
			ms: Type.Optional(Type.Integer({ minimum: 0, maximum: 30000 })),
			timeout_ms: Type.Optional(
				Type.Integer({
					minimum: 100,
					maximum: 120000,
					description:
						"Deadline in milliseconds (condition timeout for wait, JS timeout for eval, or client deadline for other operations).",
				}),
			),
			expression: Type.Optional(Type.String({ maxLength: 16384 })),
			full_page: Type.Optional(Type.Boolean()),
			annotate: Type.Optional(Type.Boolean()),
			landscape: Type.Optional(Type.Boolean()),
			print_background: Type.Optional(Type.Boolean()),
			scale: Type.Optional(Type.Number({ minimum: 0.1, maximum: 2.0 })),
			page_ranges: Type.Optional(Type.String({ maxLength: 128 })),
			url_pattern: Type.Optional(Type.String({ maxLength: 1024 })),
			mode: Type.Optional(
				Type.Union([
					Type.Literal("block"),
					Type.Literal("mock"),
					Type.Literal("headers"),
				]),
			),
			status: Type.Optional(Type.Integer({ minimum: 100, maximum: 599 })),
			body: Type.Optional(Type.String({ maxLength: 262144 })),
			content_type: Type.Optional(Type.String({ maxLength: 256 })),
			headers: Type.Optional(
				Type.Record(Type.String(), Type.String({ maxLength: 4096 })),
			),
			clear: Type.Optional(Type.Boolean()),
			request_id: Type.Optional(Type.String({ maxLength: 256 })),
			action: Type.Optional(
				Type.Union([
					Type.Literal("get"),
					Type.Literal("set"),
					Type.Literal("delete"),
					Type.Literal("clear"),
					Type.Literal("add"),
					Type.Literal("list"),
				]),
			),
			urls: Type.Optional(
				Type.Array(Type.String({ maxLength: 4096 }), { maxItems: 64 }),
			),
			cookies: Type.Optional(
				Type.Array(
					Type.Object({
						name: Type.String({ minLength: 1, maxLength: 256 }),
						value: Type.String({ maxLength: 8192 }),
						url: Type.Optional(Type.String({ maxLength: 4096 })),
						domain: Type.Optional(Type.String({ maxLength: 512 })),
						path: Type.Optional(Type.String({ maxLength: 1024 })),
						secure: Type.Optional(Type.Boolean()),
						http_only: Type.Optional(Type.Boolean()),
						same_site: Type.Optional(Type.String({ maxLength: 32 })),
						expires: Type.Optional(Type.Number()),
					}),
					{ minItems: 1, maxItems: 64 },
				),
			),
			name: Type.Optional(Type.String({ maxLength: 256 })),
			domain: Type.Optional(Type.String({ maxLength: 512 })),
			path: Type.Optional(Type.String({ maxLength: 1024 })),
			files: Type.Optional(
				Type.Array(Type.String({ minLength: 1, maxLength: 4096 }), {
					minItems: 1,
					maxItems: 32,
				}),
			),
			accept: Type.Optional(Type.Boolean()),
			prompt_text: Type.Optional(Type.String({ maxLength: 4096 })),
			target_id: Type.Optional(Type.String({ maxLength: 256 })),
			steps: Type.Optional(
				Type.Array(Type.Record(Type.String(), Type.Unknown()), {
					minItems: 1,
					maxItems: 100,
				}),
			),
		}),
		async execute(_id, params, signal, _on_update, context) {
			/** @type {Record<string, Set<string>>} */
			const operation_fields = {
				navigate: new Set([
					"operation",
					"url",
					"wait_ms",
					"wait_until",
					"snapshot",
					"format",
					"main_only",
					"max_chars",
					"chromium",
					"cdp_url",
					"profile_dir",
					"block_ads",
					"auto_dismiss_dialogs",
					"humanize",
					"enable_console",
					"allow_file",
					"block_private_networks",
					"allowed_origins",
					"ignore_https_errors",
				]),
				snapshot: new Set([
					"operation",
					"max_chars",
					"format",
					"main_only",
					"include_images",
				]),
				extract: new Set(["operation", "spec"]),
				links: new Set(["operation", "limit"]),
				tables: new Set(["operation", "limit"]),
				metadata: new Set(["operation"]),
				click: new Set(["operation", "ref", "selector", "force", "observe"]),
				hover: new Set(["operation", "ref", "selector"]),
				type: new Set([
					"operation",
					"ref",
					"selector",
					"text",
					"secret_env",
					"submit",
					"observe",
				]),
				fill: new Set([
					"operation",
					"ref",
					"selector",
					"text",
					"secret_env",
					"submit",
					"observe",
				]),
				select: new Set([
					"operation",
					"ref",
					"selector",
					"value",
					"label",
					"observe",
				]),
				check: new Set([
					"operation",
					"ref",
					"selector",
					"checked",
					"force",
					"observe",
				]),
				press_key: new Set(["operation", "key", "observe"]),
				scroll: new Set(["operation", "ref", "selector", "delta_x", "delta_y"]),
				wait: new Set(["operation", "selector", "text", "ms", "timeout_ms"]),
				eval: new Set(["operation", "expression", "timeout_ms"]),
				screenshot: new Set([
					"operation",
					"full_page",
					"ref",
					"selector",
					"annotate",
				]),
				pdf: new Set([
					"operation",
					"path",
					"landscape",
					"print_background",
					"scale",
					"page_ranges",
				]),
				downloads: new Set(["operation", "wait_ms", "clear"]),
				route: new Set([
					"operation",
					"action",
					"url_pattern",
					"mode",
					"status",
					"body",
					"content_type",
					"headers",
				]),
				console: new Set(["operation", "clear"]),
				network: new Set(["operation", "clear"]),
				network_body: new Set(["operation", "request_id", "max_bytes"]),
				cookies: new Set([
					"operation",
					"action",
					"urls",
					"cookies",
					"name",
					"url",
					"domain",
					"path",
				]),
				upload: new Set(["operation", "ref", "selector", "files", "observe"]),
				dialog: new Set(["operation", "accept", "prompt_text"]),
				tabs: new Set(["operation"]),
				new_tab: new Set(["operation", "url"]),
				switch_tab: new Set(["operation", "target_id"]),
				close_tab: new Set(["operation", "target_id"]),
				back: new Set(["operation"]),
				forward: new Set(["operation"]),
				reload: new Set(["operation", "ignore_cache"]),
				viewport: new Set(["operation", "width", "height", "mobile"]),
				frames: new Set(["operation"]),
				actions: new Set(["operation", "steps"]),
				close: new Set(["operation"]),
			};
			const schema_fields = new Set(
				Object.values(operation_fields).flatMap((fields) => [...fields]),
			);
			const optional_nonempty_strings = new Set([
				"cdp_url",
				"profile_dir",
				"ref",
				"selector",
				"secret_env",
				"value",
				"label",
				"prompt_text",
				"page_ranges",
				"url_pattern",
				"content_type",
				"name",
				"domain",
				"format",
				"wait_until",
				"action",
				"mode",
			]);
			/**
			 * @param {Record<string, unknown>} raw_step
			 * @returns {Record<string, unknown>}
			 */
			const normalize_step = (raw_step) => {
				const op =
					typeof raw_step.operation === "string" ? raw_step.operation : "";
				const allowed = operation_fields[op];
				/** @type {Record<string, unknown>} */
				const step = {};
				for (const [key, value] of Object.entries(raw_step)) {
					if (value === undefined) continue;
					// Strip sibling-operation schema fields populated with defaults by strict-JSON models,
					// while preserving truly unknown fields so the daemon still catches typos.
					if (allowed && schema_fields.has(key) && !allowed.has(key)) continue;
					if (value === "" && optional_nonempty_strings.has(key)) continue;
					if (op === "wait" && key === "text" && value === "") continue;
					if (
						op === "cookies" &&
						(key === "url" || key === "path") &&
						value === ""
					) {
						continue;
					}
					if (
						(op === "navigate" || op === "snapshot") &&
						key === "max_chars" &&
						value === 0
					) {
						continue;
					}
					step[key] = value;
				}
				if (
					op === "wait" &&
					step.ms === 0 &&
					(step.selector !== undefined || step.text !== undefined)
				) {
					delete step.ms;
				}
				if (op === "navigate" && step.chromium === undefined) {
					step.chromium = chromium;
				}
				if (op === "upload" && Array.isArray(step.files)) {
					step.files = step.files.map((item) =>
						typeof item === "string"
							? resolve_upload_path(context.cwd, item)
							: item,
					);
				}
				if (op === "pdf" && typeof step.path === "string") {
					step.path = resolve_upload_path(context.cwd, step.path);
				}
				if (op === "actions" && Array.isArray(step.steps)) {
					step.steps = step.steps.map((child) =>
						child && typeof child === "object"
							? normalize_step(/** @type {Record<string, unknown>} */ (child))
							: child,
					);
				}
				return step;
			};
			const payload = normalize_step(params);
			const op = typeof params.operation === "string" ? params.operation : "";
			const requested_timeout =
				typeof params.timeout_ms === "number" && params.timeout_ms > 0
					? params.timeout_ms
					: undefined;
			const call_timeout_ms =
				op === "eval" && requested_timeout !== undefined
					? Math.max(45_000, requested_timeout + 10_000)
					: op === "wait"
						? Math.max(45_000, (requested_timeout ?? 10_000) + 10_000)
						: (requested_timeout ?? 45_000);
			const reply = await worker.call(payload, {
				signal,
				timeout_ms: call_timeout_ms,
			});
			if (!reply.ok) {
				const err = {
					kind: "error",
					error: "browser_failed",
					message: reply.error ?? "Browser operation failed",
				};
				return {
					content: [
						{
							type: /** @type {"text"} */ ("text"),
							text: `browser_failed: ${err.message}`,
						},
					],
					details: err,
					structuredContent: err,
					isError: true,
				};
			}
			return format_browser_output(reply.value);
		},
	});

	pi.on("session_shutdown", async () => {
		await worker.close();
	});
}
