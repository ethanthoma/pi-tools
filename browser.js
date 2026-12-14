import { Type } from "typebox";
import { Worker } from "./worker.js";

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
const output_schema = Type.Union([
	Type.Object({
		kind: Type.Literal("navigated"),
		url: Type.String(),
		title: Type.String(),
		dialogs: Type.Array(Type.Unknown()),
	}),
	Type.Object({
		kind: Type.Literal("snapshot"),
		url: Type.String(),
		title: Type.String(),
		ref_count: Type.Integer(),
		text: Type.String(),
		truncated: Type.Boolean(),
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
	}),
	Type.Object({
		kind: Type.Literal("hovered"),
		x: Type.Number(),
		y: Type.Number(),
	}),
	Type.Object({
		kind: Type.Literal("typed"),
		length: Type.Integer(),
		submitted: Type.Boolean(),
	}),
	Type.Object({ kind: Type.Literal("key_pressed"), key: Type.String() }),
	Type.Object({
		kind: Type.Literal("scrolled"),
		delta_x: Type.Number(),
		delta_y: Type.Number(),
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
	}),
	Type.Object({
		kind: Type.Union([Type.Literal("console"), Type.Literal("network")]),
		entries: Type.Array(Type.Unknown()),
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
	Type.Object({ kind: Type.Literal("closed") }),
	Type.Object({
		kind: Type.Literal("error"),
		error: Type.String(),
		message: Type.String(),
	}),
]);

/** @param {import("@earendil-works/pi-coding-agent").ExtensionAPI} pi */
export default function register_browser(pi) {
	pi.registerTool({
		name: "browser",
		outputSchema: output_schema,
		label: "Browser",
		description:
			"Control headless Chromium over Chrome DevTools Protocol (CDP) with accessibility-tree refs (e1, e2...), trusted input events, console/network capture, smart waits, tabs, iframes, JS dialogs, and screenshots. Call navigate first, snapshot to inspect interactive refs, and close when done.",
		promptSnippet:
			"Browse the web and inspect JS-rendered pages over Chrome DevTools Protocol",
		promptGuidelines: [
			"Use browser navigate + snapshot to read web pages and get accessibility refs (e1, e2...) for click, hover, and type.",
			"Use console/network to debug JS errors and failed requests, wait for SPA updates, and call close when finished.",
		],
		parameters: Type.Object({
			operation: Type.Union(
				[
					Type.Literal("navigate"),
					Type.Literal("snapshot"),
					Type.Literal("click"),
					Type.Literal("hover"),
					Type.Literal("type"),
					Type.Literal("press_key"),
					Type.Literal("scroll"),
					Type.Literal("wait"),
					Type.Literal("eval"),
					Type.Literal("screenshot"),
					Type.Literal("console"),
					Type.Literal("network"),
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
					Type.Literal("close"),
				],
				{
					description:
						"Send only fields for this operation. navigate: url, wait_ms, cdp_url, profile_dir, block_ads, auto_dismiss_dialogs, humanize, enable_console. snapshot: max_chars. click/hover/type: ref or selector. type also takes text, submit. press_key: key. scroll: delta_x, delta_y. wait: selector, text, ms. eval: expression. screenshot: full_page. console/network: clear. dialog: accept, prompt_text. new_tab: url. switch_tab/close_tab: target_id. reload: ignore_cache. viewport: width, height, mobile. tabs/back/forward/frames/close: no fields.",
				},
			),
			url: Type.Optional(Type.String({ maxLength: 4096 })),
			wait_ms: Type.Optional(Type.Integer({ minimum: 0, maximum: 30000 })),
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
			max_chars: Type.Optional(Type.Integer({ minimum: 256, maximum: 32000 })),
			ref: Type.Optional(
				Type.String({
					description: "Accessibility-tree ref from snapshot (e.g. e1)",
				}),
			),
			selector: Type.Optional(Type.String({ maxLength: 1024 })),
			text: Type.Optional(Type.String({ maxLength: 8192 })),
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
					maximum: 30000,
					description:
						"Client response deadline in milliseconds. For wait, sets the condition timeout instead.",
				}),
			),
			expression: Type.Optional(Type.String({ maxLength: 16384 })),
			full_page: Type.Optional(Type.Boolean()),
			clear: Type.Optional(Type.Boolean()),
			accept: Type.Optional(Type.Boolean()),
			prompt_text: Type.Optional(Type.String({ maxLength: 4096 })),
			target_id: Type.Optional(Type.String({ maxLength: 256 })),
		}),
		async execute(_id, params, signal) {
			const { timeout_ms, ...request } = params;
			const waiting = request.operation === "wait";
			const payload =
				request.operation === "navigate" ? { ...request, chromium } : request;
			const reply = await worker.call(waiting ? params : payload, {
				signal,
				timeout_ms: waiting ? 45_000 : (timeout_ms ?? 45_000),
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
			const value = reply.value;
			if (value.kind === "screenshot") {
				return {
					content: [
						{
							type: /** @type {"image"} */ ("image"),
							data: value.data,
							mimeType: value.mimeType,
						},
					],
					details: { kind: "screenshot", mimeType: value.mimeType },
					structuredContent: value,
					isError: false,
				};
			}
			const text =
				value.kind === "snapshot"
					? `${value.text}${value.truncated ? "\n\n[truncated]" : ""}`
					: JSON.stringify(value, null, 2);
			return {
				content: [{ type: /** @type {"text"} */ ("text"), text }],
				details: value,
				structuredContent: value,
				isError: false,
			};
		},
	});

	pi.on("session_shutdown", async () => {
		await worker.close();
	});
}
