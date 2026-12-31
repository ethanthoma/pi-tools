import { statSync } from "node:fs";
import { homedir } from "node:os";
import { resolve } from "node:path";
import {
	createReadTool,
	withFileMutationQueue,
} from "@earendil-works/pi-coding-agent";
import { Text } from "@earendil-works/pi-tui";
import { Type } from "typebox";
import { Worker } from "./worker.js";

const PIPE_FILTER_COMMANDS = new Set([
	"cut",
	"egrep",
	"fgrep",
	"grep",
	"head",
	"nl",
	"rg",
	"sort",
	"tail",
	"uniq",
	"wc",
]);
const GREP_VALUE_FLAGS = new Set([
	"-A",
	"-B",
	"-C",
	"-D",
	"-T",
	"-d",
	"-e",
	"-g",
	"-m",
	"-t",
	"--after-context",
	"--before-context",
	"--color",
	"--context",
	"--devices",
	"--directories",
	"--exclude",
	"--exclude-dir",
	"--glob",
	"--include",
	"--label",
	"--max-count",
	"--max-depth",
	"--regexp",
	"--type",
	"--type-not",
]);
const FIND_BLOCKED_ACTIONS = new Set([
	"-delete",
	"-exec",
	"-execdir",
	"-fls",
	"-fprint",
	"-fprint0",
	"-fprintf",
	"-ok",
	"-okdir",
	"-printf",
]);
const SED_PRINT_RANGE =
	/^\s*(?:\d+(?:\s*,\s*(?:\d+|\$))?|\$)\s*p(?:\s*;\s*\d+\s*q)?\s*$/;

/**
 * Split a simple shell command into statements and pipe stages.
 * Returns null for any complex shell syntax so legitimate commands fail open.
 * @param {string} command
 * @returns {string[][][] | null}
 */
function parse_simple_shell(command) {
	/** @type {string[][][]} */
	const statements = [];
	/** @type {string[][]} */
	let pipeline = [];
	/** @type {string[]} */
	let words = [];
	let current = "";
	let in_word = false;
	/** @type {"" | "'" | '"'} */
	let quote = "";

	const flush_word = () => {
		if (in_word) {
			words.push(current);
			current = "";
			in_word = false;
		}
	};
	const flush_stage = () => {
		flush_word();
		if (!words.length) return false;
		pipeline.push(words);
		words = [];
		return true;
	};
	const flush_statement = () => {
		flush_word();
		if (words.length) {
			pipeline.push(words);
			words = [];
		} else if (pipeline.length) {
			return false;
		}
		if (pipeline.length) {
			statements.push(pipeline);
			pipeline = [];
		}
		return true;
	};

	for (let i = 0; i < command.length; i++) {
		const ch = command[i];
		const next = command[i + 1];
		if (quote === "'") {
			if (ch === "'") {
				quote = "";
			} else {
				current += ch;
			}
			continue;
		}
		if (quote === '"') {
			if (ch === '"') {
				quote = "";
			} else if (ch === "`" || (ch === "$" && next === "(")) {
				return null;
			} else if (ch === "\\" && next !== undefined) {
				current += next;
				i++;
			} else {
				current += ch;
			}
			continue;
		}
		if (ch === "'" || ch === '"') {
			quote = ch;
			in_word = true;
			continue;
		}
		if (ch === "\\") {
			if (next === undefined) return null;
			if (next !== "\n") {
				current += next;
				in_word = true;
			}
			i++;
			continue;
		}
		if (
			ch === ">" ||
			ch === "<" ||
			ch === "`" ||
			ch === "(" ||
			ch === ")" ||
			ch === "{" ||
			ch === "}" ||
			(ch === "$" && next === "(")
		) {
			return null;
		}
		if (ch === ";") {
			if (!flush_statement()) return null;
			continue;
		}
		if (ch === "\n") {
			if (!flush_statement()) return null;
			continue;
		}
		if (ch === "&") {
			if (next !== "&") return null;
			if (!flush_statement()) return null;
			i++;
			continue;
		}
		if (ch === "|") {
			if (next === "|") return null;
			if (!flush_stage()) return null;
			continue;
		}
		if (ch === " " || ch === "\t" || ch === "\r") {
			flush_word();
			continue;
		}
		current += ch;
		in_word = true;
	}
	if (quote !== "") return null;
	if (!flush_statement()) return null;
	return statements.length ? statements : null;
}

/**
 * @param {string[]} args
 * @returns {{ tool: "read" | "search" | "find", paths: string[] } | null}
 */
function classify_inspection_stage(args) {
	const command = args[0];
	if (!command || command.includes("=")) return null;
	const rest = args.slice(1);
	if (command === "cat") {
		/** @type {string[]} */
		const paths = [];
		let after_end = false;
		for (const arg of rest) {
			if (!after_end && arg === "--") {
				after_end = true;
				continue;
			}
			if (arg === "-") return null;
			if (!after_end && arg.startsWith("-")) continue;
			paths.push(arg);
		}
		return paths.length ? { tool: "read", paths } : null;
	}
	if (command === "head" || command === "tail") {
		/** @type {string[]} */
		const paths = [];
		let after_end = false;
		for (let i = 0; i < rest.length; i++) {
			const arg = rest[i];
			if (!after_end && arg === "--") {
				after_end = true;
				continue;
			}
			if (arg === "-") return null;
			if (!after_end && arg.startsWith("-")) {
				if (
					command === "tail" &&
					(arg === "-f" ||
						arg === "-F" ||
						arg === "--follow" ||
						arg.startsWith("--follow=") ||
						arg === "--retry" ||
						/^-[a-zA-Z]*[fF]/.test(arg))
				) {
					return null;
				}
				if (
					arg === "-n" ||
					arg === "-c" ||
					arg === "--lines" ||
					arg === "--bytes"
				) {
					i++;
				}
				continue;
			}
			paths.push(arg);
		}
		return paths.length ? { tool: "read", paths } : null;
	}
	if (command === "sed") {
		let quiet = false;
		/** @type {string[]} */
		const scripts = [];
		/** @type {string[]} */
		const positionals = [];
		let after_end = false;
		for (let i = 0; i < rest.length; i++) {
			const arg = rest[i];
			if (!after_end && arg === "--") {
				after_end = true;
				continue;
			}
			if (!after_end && arg.startsWith("-") && arg.length > 1) {
				if (arg === "-n" || arg === "--quiet" || arg === "--silent") {
					quiet = true;
				} else if (
					arg === "-E" ||
					arg === "-r" ||
					arg === "--regexp-extended"
				) {
					continue;
				} else if (arg === "-e" || arg === "--expression") {
					if (i + 1 >= rest.length) return null;
					scripts.push(rest[++i]);
				} else if (arg.startsWith("--expression=")) {
					scripts.push(arg.slice("--expression=".length));
				} else {
					return null;
				}
				continue;
			}
			positionals.push(arg);
		}
		if (!quiet) return null;
		const files = scripts.length ? positionals : positionals.slice(1);
		if (!scripts.length && positionals.length) scripts.push(positionals[0]);
		if (!scripts.length || !files.length || files.includes("-")) return null;
		if (!scripts.every((script) => SED_PRINT_RANGE.test(script))) return null;
		return { tool: "read", paths: files };
	}
	if (
		command === "grep" ||
		command === "egrep" ||
		command === "fgrep" ||
		command === "rg"
	) {
		let has_pattern_flag = false;
		let recursive = command === "rg";
		/** @type {string[]} */
		const positionals = [];
		let after_end = false;
		for (let i = 0; i < rest.length; i++) {
			const arg = rest[i];
			if (!after_end && arg === "--") {
				after_end = true;
				continue;
			}
			if (!after_end && arg.startsWith("-") && arg.length > 1) {
				if (arg === "-f" || arg === "--file" || arg.startsWith("--file=")) {
					return null;
				}
				if (arg === "-e" || arg === "--regexp") {
					has_pattern_flag = true;
					i++;
					continue;
				}
				if (arg.startsWith("--regexp=")) {
					has_pattern_flag = true;
					continue;
				}
				if (GREP_VALUE_FLAGS.has(arg)) {
					i++;
					continue;
				}
				if (
					arg === "-r" ||
					arg === "-R" ||
					arg === "--recursive" ||
					arg === "--dereference-recursive" ||
					/^-[a-zA-Z]*[rR]/.test(arg)
				) {
					recursive = true;
				}
				continue;
			}
			positionals.push(arg);
		}
		const paths = has_pattern_flag ? positionals : positionals.slice(1);
		if (!has_pattern_flag && !positionals.length) return null;
		if (paths.includes("-")) return null;
		if (!paths.length && !recursive) return null;
		return { tool: "search", paths };
	}
	if (command === "find") {
		/** @type {string[]} */
		const paths = [];
		let collecting_paths = true;
		for (const arg of rest) {
			if (FIND_BLOCKED_ACTIONS.has(arg)) return null;
			if (collecting_paths) {
				if (arg.startsWith("-") || arg === "!" || arg === "," || arg === "(") {
					collecting_paths = false;
				} else {
					paths.push(arg);
				}
			}
		}
		return { tool: "find", paths };
	}
	return null;
}

/**
 * @param {string[]} args
 * @returns {boolean}
 */
function is_readonly_pipe_filter(args) {
	const command = args[0];
	if (!command) return false;
	if (command === "sed") {
		return (
			args.includes("-n") &&
			!args.some(
				(arg) =>
					arg === "-i" || arg.startsWith("-i") || arg.startsWith("--in-place"),
			)
		);
	}
	if (command === "tail") {
		return !args.some(
			(arg) =>
				arg === "-f" ||
				arg === "-F" ||
				arg === "--follow" ||
				arg.startsWith("--follow="),
		);
	}
	return PIPE_FILTER_COMMANDS.has(command);
}

/**
 * @param {string} cwd
 * @param {string} raw_path
 * @returns {boolean}
 */
function path_requires_shell(cwd, raw_path) {
	if (
		raw_path === "/proc" ||
		raw_path.startsWith("/proc/") ||
		raw_path === "/sys" ||
		raw_path.startsWith("/sys/") ||
		raw_path === "/dev" ||
		raw_path.startsWith("/dev/")
	) {
		return true;
	}
	if (/[*?[\]]/.test(raw_path)) return false;
	const resolved = absolute_path(cwd, raw_path);
	try {
		const stats = statSync(resolved);
		if (!stats.isFile() && !stats.isDirectory()) return true;
	} catch {
		/* Missing or unexpanded paths are checked by the file tools. */
	}
	return false;
}

/**
 * Return a block reason if a bash command only reads, searches, or finds files
 * that the structured file tools handle directly.
 * @param {string} command
 * @param {string} cwd
 * @param {string[]} active_tools
 * @returns {string | null}
 */
function blocked_file_inspection_reason(command, cwd, active_tools) {
	const statements = parse_simple_shell(command);
	if (!statements) return null;
	/** @type {Set<"read" | "search" | "find">} */
	const needed_tools = new Set();
	/** @type {string[]} */
	const paths = [];
	for (const pipeline of statements) {
		const primary = classify_inspection_stage(pipeline[0]);
		if (!primary) return null;
		for (let i = 1; i < pipeline.length; i++) {
			if (!is_readonly_pipe_filter(pipeline[i])) return null;
		}
		needed_tools.add(primary.tool);
		paths.push(...primary.paths);
	}
	const active = new Set(active_tools);
	for (const tool of needed_tools) {
		if (!active.has(tool)) return null;
	}
	if (paths.some((target) => path_requires_shell(cwd, target))) {
		return null;
	}
	const tools_list = [...needed_tools].join("/");
	const batch_hint =
		statements.length > 1 && active.has("codemode")
			? " Batch multiple file calls in codemode instead of chaining shell commands."
			: "";
	return `Use ${tools_list} instead of shell file inspection (read streams files of any size with offset/limit; search streams files of any size across all cores and accepts a directory or single file path as root).${batch_hint}`;
}

const nix_bin = "@piFiles@/bin/pi-files";
const binary =
	process.env.PI_FILES_BIN ??
	(nix_bin.startsWith("/")
		? nix_bin
		: new URL("target/release/pi-files", import.meta.url).pathname);
const worker = new Worker(binary);
const line = Type.Integer({ minimum: 1 });
const failure_schema = Type.Object({
	kind: Type.Literal("error"),
	error: Type.String(),
	message: Type.String(),
	current_revision: Type.Optional(Type.String()),
});
const text_schema = Type.Object({
	kind: Type.Literal("read"),
	path: Type.String(),
	revision: Type.String(),
	content: Type.String(),
	start_line: line,
	end_line: Type.Union([line, Type.Null()]),
	total_lines: Type.Integer({ minimum: 0 }),
	next_line: Type.Union([line, Type.Null()]),
	byte_offset: Type.Optional(Type.Integer({ minimum: 0 })),
	next_byte_offset: Type.Optional(Type.Integer({ minimum: 0 })),
	line_truncated: Type.Optional(Type.Boolean()),
	complete: Type.Boolean(),
});
const image_schema = Type.Object({
	type: Type.Literal("image"),
	data: Type.String(),
	mimeType: Type.String(),
	note: Type.String(),
});
const edited_schema = Type.Object({
	kind: Type.Literal("edited"),
	path: Type.String(),
	revision: Type.String(),
	diff: Type.String(),
	diff_complete: Type.Boolean(),
	changed: Type.Boolean(),
});
const page_fields = {
	root: Type.String(),
	next_cursor: Type.Union([Type.String(), Type.Null()]),
	complete: Type.Boolean(),
};
const found_schema = Type.Object({
	kind: Type.Literal("found"),
	...page_fields,
	matches: Type.Array(
		Type.Object({
			path: Type.String(),
			match_kind: Type.Union([
				Type.Literal("glob"),
				Type.Literal("exact_path"),
				Type.Literal("exact_filename"),
				Type.Literal("path_component"),
				Type.Literal("fuzzy"),
			]),
			score: Type.Integer({ minimum: 0 }),
		}),
	),
});
const searched_schema = Type.Object({
	kind: Type.Literal("searched"),
	...page_fields,
	skipped: Type.Object({
		binary: Type.Integer({ minimum: 0 }),
		oversized: Type.Integer({ minimum: 0 }),
	}),
	matches: Type.Array(
		Type.Object({
			path: Type.String(),
			revision: Type.String(),
			line: Type.Integer({
				minimum: 1,
				description: "Matching line, excluding context",
			}),
			start_line: line,
			end_line: line,
			content: Type.String({
				description:
					"Exact source from start_line through end_line, including context and original line endings",
			}),
		}),
	),
});
const discovery_parameters = {
	query: Type.String({ minLength: 1, maxLength: 1024 }),
	root: Type.Optional(
		Type.String({ description: "Directory, relative to cwd by default" }),
	),
	include: Type.Optional(
		Type.Array(Type.String({ maxLength: 1024 }), { maxItems: 32 }),
	),
	exclude: Type.Optional(
		Type.Array(Type.String({ maxLength: 1024 }), { maxItems: 32 }),
	),
	hidden: Type.Optional(Type.Boolean()),
	limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	cursor: Type.Optional(Type.String({ maxLength: 256 })),
};

/**
 * @param {string} cwd
 * @param {string} path
 * @returns {string}
 */
function absolute_path(cwd, path) {
	const unprefixed = path.startsWith("@") ? path.slice(1) : path;
	return resolve(
		cwd,
		unprefixed.startsWith("~/")
			? resolve(homedir(), unprefixed.slice(2))
			: unprefixed,
	);
}

/**
 * @param {object} payload
 * @param {AbortSignal} [signal]
 * @returns {Promise<any>}
 */
async function request(payload, signal) {
	const reply = await worker.call(payload, { signal });
	return reply.response;
}

/**
 * @param {any} data
 * @param {boolean} [numbered]
 */
function tool_result(data, numbered = true) {
	let text = "";
	switch (data.kind) {
		case "error":
			text = data.current_revision
				? `${data.error}: ${data.message} (current_revision: ${data.current_revision})`
				: `${data.error}: ${data.message}`;
			break;
		case "read": {
			const body =
				numbered && data.content.length > 0
					? data.content
							.split(/(?<=\n)/)
							.map(
								(/** @type {string} */ value, /** @type {number} */ index) =>
									`${data.start_line + index} | ${value}`,
							)
							.join("")
					: data.content;
			const range =
				data.end_line === null ? "EOF" : `${data.start_line}-${data.end_line}`;
			const chunk_info =
				data.line_truncated || data.byte_offset !== undefined
					? `, byte_offset: ${data.byte_offset ?? 0}, next_byte_offset: ${data.next_byte_offset ?? null}`
					: "";
			text = `${data.path}\nrevision: ${data.revision}\nlines: ${range} of ${data.total_lines}\ncomplete: ${data.complete}, next_line: ${data.next_line}${chunk_info}\n\n${body}`;
			break;
		}
		case "edited":
			text = `${data.path}\nrevision: ${data.revision}\n${data.changed ? "Applied" : "Unchanged"}\n${data.diff}${data.diff_complete ? "" : "\nDiff preview truncated. Read the changed ranges to inspect the result."}`;
			break;
		case "found":
			text = `${data.root}\ncomplete: ${data.complete}, next_cursor: ${data.next_cursor}\n${data.matches.map((/** @type {any} */ match) => `${match.path} [${match.match_kind}, score: ${match.score}]`).join("\n")}`;
			break;
		case "searched":
			text = `${data.root}\ncomplete: ${data.complete}, next_cursor: ${data.next_cursor}\nskipped binary: ${data.skipped.binary}, oversized: ${data.skipped.oversized}\n\n${data.matches.map((/** @type {any} */ match) => `${match.path}:${match.line}\nrevision: ${match.revision}\nlines: ${match.start_line}-${match.end_line}\n${match.content}`).join("\n\n")}`;
			break;
		case "patched":
			text = data.files
				.map(
					(/** @type {any} */ f) =>
						`${f.action}: ${f.path}${f.revision ? ` (${f.revision})` : ""}`,
				)
				.join("\n");
			break;
	}
	return {
		content: [{ type: /** @type {"text"} */ ("text"), text }],
		details: data,
		structuredContent: data,
		isError: data.kind === "error",
	};
}

/** @param {import("@earendil-works/pi-coding-agent").ExtensionAPI} pi */
export default function register(pi) {
	const scripts = new Map();
	pi.on("tool_execution_start", (event) => {
		if (event.toolName === "codemode")
			scripts.set(event.toolCallId, performance.now());
	});
	pi.on("tool_execution_end", (event) => {
		if (event.toolName === "codemode") scripts.delete(event.toolCallId);
	});
	pi.on("session_shutdown", () => {
		scripts.clear();
	});
	pi.on("before_agent_start", (event) => {
		if (event.systemPromptOptions.toolSnippets.bash) {
			event.systemPromptOptions.toolSnippets.bash =
				"Execute shell commands for builds, git, and OS tasks (use read, search, find, edit for files)";
		}
	});
	pi.on("tool_call", (event, context) => {
		if (event.toolName !== "bash") return;
		const input = /** @type {{command?: unknown, timeout?: number}} */ (
			event.input
		);
		if (event.parentToolCallId) {
			const started = scripts.get(event.parentToolCallId);
			if (started !== undefined) {
				const remaining = Math.floor(15 - (performance.now() - started) / 1000);
				if (remaining < 1 || (input.timeout ?? 0) > 15) {
					return {
						block: true,
						reason:
							"Nested shell budget is 15s per script. Use monitor with yield_ms:0 for long commands, not polling loops.",
					};
				}
				input.timeout = Math.min(input.timeout ?? remaining, remaining);
			}
		}
		if (typeof input.command === "string") {
			const reason = blocked_file_inspection_reason(
				input.command,
				context.cwd,
				pi.getActiveTools(),
			);
			if (reason) return { block: true, reason };
		}
	});
	pi.on("tool_result", (event) => {
		if (event.toolName !== "codemode") return;
		const calls =
			/** @type {{calls?: {id:string,name:string,status:string,args?:string,durationMs?:number}[]}} */ (
				event.details
			)?.calls;
		if (!Array.isArray(calls)) return;
		const failures = calls.filter((call) => call.status !== "ok");
		const slow = calls.some(
			(call) => call.name === "bash" && (call.durationMs ?? 0) >= 10000,
		);
		if (!event.isError && !failures.length && !slow) return;
		const mutations = calls
			.filter(
				(call) => call.status === "ok" && ["edit", "write"].includes(call.name),
			)
			.map((call) => {
				let path;
				try {
					path = JSON.parse(call.args ?? "{}").path;
				} catch {
					/* Recorded arguments may be clipped. */
				}
				return {
					id: call.id,
					name: call.name,
					...(typeof path === "string" ? { path: path.slice(0, 256) } : {}),
				};
			});
		const summary = {
			failed: failures.length,
			completedFileCalls: mutations.slice(0, 16),
			fileCallCount: mutations.length,
		};
		const notes = [];
		if (failures.length)
			notes.push(
				"Child operations reporting errors: " +
					failures.length +
					"/" +
					calls.length +
					" (" +
					failures
						.slice(0, 8)
						.map((c) => c.name)
						.join(", ") +
					"). Check results before assuming success.",
			);
		if (mutations.length)
			notes.push(
				"Completed file calls were not rolled back: " + JSON.stringify(summary),
			);
		if (slow)
			notes.push(
				"Slow nested shell: use monitor with yield_ms:0 instead of waiting in codemode.",
			);
		if (!notes.length) return;
		return {
			details: { .../** @type {object} */ (event.details), partial: summary },
			content: [...event.content, { type: "text", text: notes.join("\n") }],
		};
	});
	pi.registerTool({
		name: "find",
		label: "Find",
		description:
			"Find regular workspace files using fuzzy filenames (default, case-insensitive subsequences) or explicit glob mode. Exact paths and filenames outrank fuzzy matches. Honors .gitignore and .ignore, excludes hidden files by default, never follows symlinks or enters .git. root defaults to cwd. include/exclude are root-relative glob lists. Returns paths, not content revisions. Default page: 20, maximum 100, within 32 KiB.",
		promptSnippet: "Discover filenames with structured fuzzy or glob results",
		promptGuidelines: [
			"Use find for filenames and search for file contents instead of shell find/rg/grep pipelines. Narrow root and use include/exclude globs when possible.",
			"Follow next_cursor with the same query, scope, and mode until null. Restart without cursor after stale_cursor. Find returns paths only. Read relevant content before editing.",
		],
		parameters: Type.Object({
			...discovery_parameters,
			mode: Type.Optional(
				Type.Union([Type.Literal("fuzzy"), Type.Literal("glob")]),
			),
		}),
		outputSchema: Type.Union([found_schema, failure_schema]),
		renderCall(args, theme) {
			return new Text(
				`${theme.fg("toolTitle", theme.bold("find"))} ${theme.fg("accent", args.query ?? "")} ${theme.fg("toolOutput", `in ${args.root ?? "."} (${args.mode ?? "fuzzy"})`)}`,
				0,
				0,
			);
		},
		async execute(_id, params, signal, _on_update, context) {
			const { root, include, exclude, hidden, cursor, ...options } = params;
			const trimmed_cursor =
				typeof cursor === "string" && cursor.trim() !== "" ? cursor : undefined;
			return tool_result(
				await request(
					{
						...options,
						...(trimmed_cursor ? { cursor: trimmed_cursor } : {}),
						operation: "find",
						scope: {
							root: absolute_path(context.cwd, root?.trim() || "."),
							include,
							exclude,
							hidden,
						},
					},
					signal,
				),
			);
		},
	});

	pi.registerTool({
		name: "search",
		label: "Search",
		description:
			"Search NUL-free UTF-8 files of any size in parallel across all cores, one line at a time. root may be a directory or a single file path (relative to cwd by default). Literal and case-sensitive by default, with explicit regex mode and case_sensitive=false. Directory searches use the same include/exclude/hidden rules as find. Returns exact whole-line content, 1-based line ranges, and freshly validated revisions usable by edit. context is 0..5 lines on each side. Empty matches succeed. Follow next_cursor for continuation. Unreadable files fail explicitly. Default page: 20, maximum 100, within 32 KiB.",
		promptSnippet:
			"Search literal text or regex with exact line context and edit revisions",
		promptGuidelines: [
			"Use search instead of shell grep/rg (pass a single file path as root to search one file without walking its parent directory). Batch multiple searches and reads in codemode instead of chaining shell grep/sed commands.",
			"Prefer literal search. Regex syntax only applies with mode=regex. No shell quoting or escaping is needed for literal queries, including leading dashes or braces.",
			"Search content contains only source bytes. A match's revision can be used for edits to the returned lines. Read surrounding code when needed and read again after stale_revision.",
			"Follow next_cursor with unchanged query, scope, mode, case sensitivity, and context. A page may be empty but still have a continuation. Check complete and skipped. Restart after stale_cursor.",
		],
		parameters: Type.Object({
			...discovery_parameters,
			root: Type.Optional(
				Type.String({
					description: "Directory or file path, relative to cwd by default",
				}),
			),
			mode: Type.Optional(
				Type.Union([Type.Literal("literal"), Type.Literal("regex")]),
			),
			case_sensitive: Type.Optional(Type.Boolean()),
			context: Type.Optional(Type.Integer({ minimum: 0, maximum: 20 })),
		}),
		outputSchema: Type.Union([searched_schema, failure_schema]),
		async execute(_id, params, signal, _on_update, context) {
			const { root, include, exclude, hidden, cursor, ...options } = params;
			const trimmed_cursor =
				typeof cursor === "string" && cursor.trim() !== "" ? cursor : undefined;
			return tool_result(
				await request(
					{
						...options,
						...(trimmed_cursor ? { cursor: trimmed_cursor } : {}),
						operation: "search",
						scope: {
							root: absolute_path(context.cwd, root?.trim() || "."),
							include,
							exclude,
							hidden,
						},
					},
					signal,
				),
			);
		},
	});

	pi.registerTool({
		name: "read",
		label: "Read",
		description:
			"Read UTF-8 text of any size with a revision and exact, unannotated structured content. Window mode streams and indexes files in parallel across all cores, returning whole lines within 32 KiB and at most 1000 lines, and UTF-8 byte-chunking arbitrarily long single lines via byte_offset/next_byte_offset without erroring. Complete mode returns the entire file up to 256 KiB or a size error, never partial content. Images use Pi's built-in reader.",
		promptSnippet: "Read text with revisions, explicit completeness, or images",
		promptGuidelines: [
			"Use read instead of shell cat, sed, head, or tail to inspect files of any size (via offset/limit, or byte_offset for giant single lines). Batch multiple reads and searches in codemode instead of chaining shell commands.",
			"Read relevant content before editing and copy its revision. Search revisions also cover the lines returned in a match. In codemode, read returns an object: use result.content, not the whole result, as file text. Check kind and complete before parsing a whole document.",
			"Use read mode=complete for whole files or JSON up to 256 KiB. For larger files, use window mode (follow next_line and next_byte_offset) or jq for JSON. Window reads return next_line without adding annotations to content.",
		],
		parameters: Type.Object({
			path: Type.String(),
			mode: Type.Optional(
				Type.Union([Type.Literal("window"), Type.Literal("complete")]),
			),
			offset: Type.Optional(line),
			byte_offset: Type.Optional(
				Type.Integer({
					minimum: 0,
					description:
						"0-based UTF-8 byte offset within offset line when streaming an oversized single line",
				}),
			),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 1000 })),
			max_bytes: Type.Optional(Type.Integer({ minimum: 1, maximum: 262144 })),
		}),
		outputSchema: Type.Union([text_schema, failure_schema, image_schema]),
		async execute(id, params, signal, on_update, context) {
			const path = absolute_path(context.cwd, params.path);
			if (/\.(png|jpe?g|gif|webp|bmp)$/i.test(path)) {
				const result = await createReadTool(context.cwd).execute(
					id,
					{ path },
					signal,
					on_update,
				);
				const image = result.content.find((block) => block.type === "image");
				if (!image) {
					throw new Error(
						result.content
							.filter((block) => block.type === "text")
							.map((block) => block.text)
							.join("\n") || "Image reader did not return an image",
					);
				}
				return {
					...result,
					details: undefined,
					structuredContent: {
						...image,
						note: result.content
							.filter((block) => block.type === "text")
							.map((block) => block.text)
							.join("\n"),
					},
				};
			}
			return tool_result(
				await request({ ...params, operation: "read", path }, signal),
				params.mode !== "complete",
			);
		},
	});

	pi.registerTool({
		name: "edit",
		label: "Edit",
		description:
			"Edit files via either (1) a Codex-style multi-file patch (pass patch: '*** Begin Patch ... *** End Patch' with @@ anchors and unique context matching), (2) exact-revision 1-based line ranges (pass path, revision, changes), or (3) no-clobber file creation (pass path, content). Pre-validates before writing and returns updated revisions.",
		promptSnippet:
			"Apply multi-file Codex patches, revision-checked line edits, or create new text files",
		promptGuidelines: [
			"Use edit (with patch for multi-file/multi-hunk changes, or path+revision+changes for exact line ranges) instead of rewriting whole files with write.",
			"In patches, include a @@ anchor header (e.g. @@ fn foo) when editing repetitive code to avoid patch_ambiguous.",
		],
		parameters: Type.Object({
			patch: Type.Optional(
				Type.String({
					minLength: 1,
					description:
						"Codex-style multi-file patch enclosed in *** Begin Patch and *** End Patch",
				}),
			),
			operation: Type.Optional(
				Type.Union([
					Type.Literal("edit"),
					Type.Literal("create"),
					Type.Literal("apply_patch"),
				]),
			),
			path: Type.Optional(Type.String()),
			revision: Type.Optional(Type.String()),
			changes: Type.Optional(
				Type.Array(
					Type.Union([
						Type.Object({
							operation: Type.Literal("replace"),
							start_line: line,
							end_line: line,
							content: Type.String(),
						}),
						Type.Object({
							operation: Type.Literal("insert_before"),
							line,
							content: Type.String({ minLength: 1 }),
						}),
					]),
					{ minItems: 1 },
				),
			),
			content: Type.Optional(Type.String()),
		}),
		outputSchema: Type.Union([
			edited_schema,
			Type.Object({
				kind: Type.Literal("patched"),
				files: Type.Array(
					Type.Object({
						path: Type.String(),
						action: Type.String(),
						revision: Type.Union([Type.String(), Type.Null()]),
					}),
				),
			}),
			failure_schema,
		]),
		async execute(_id, params, signal, _on_update, context) {
			const has_patch =
				typeof params.patch === "string" && params.patch.trim().length > 0;
			if (
				params.operation === "apply_patch" ||
				(has_patch &&
					params.operation !== "edit" &&
					params.operation !== "create")
			) {
				return tool_result(
					await request(
						{
							operation: "apply_patch",
							root: context.cwd,
							patch: params.patch ?? "",
						},
						signal,
					),
				);
			}
			if (!params.path) {
				return tool_result({
					kind: "error",
					error: "invalid_request",
					message: "Provide either patch or path",
				});
			}
			const path = absolute_path(context.cwd, params.path);
			return withFileMutationQueue(path, async () => {
				signal?.throwIfAborted();
				const operation =
					params.operation ??
					(params.content !== undefined && !params.changes ? "create" : "edit");
				const payload =
					operation === "create"
						? { operation, path, content: params.content ?? "" }
						: {
								operation,
								path,
								revision: params.revision,
								changes: params.changes,
							};
				return tool_result(await request(payload, signal));
			});
		},
	});
}
