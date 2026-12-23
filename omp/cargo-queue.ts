// cargo-queue companion for omp (installed by cargo-queue/justfile).
// The queue itself is the `cargo` in ~/.local/bin. This keeps agents from calling past it, and
// keeps omp's deadline from ending a command that is only waiting for its turn.
import type { ExtensionAPI, ToolCallEventResult } from "@oh-my-pi/pi-coding-agent";

const DEADLINE = 3600; // The most omp's bash accepts.

/** Where a shell expects a command name, after assignments and common wrappers. */
const PREFIX = String.raw`(?:^|[;&|({\n\x60])\s*(?:(?:\w+=\S*|env|command|exec|nohup|time|nice|sudo|timeout\s+\S+)\s+)*`;
const BYPASS = [
	new RegExp(String.raw`${PREFIX}["']?[^\s"';&|]*/\.cargo/bin/cargo(?:\.rustup)?(?![\w./-])`),
	new RegExp(String.raw`${PREFIX}["']?[^\s"';&|]*/toolchains/[^\s"';&|]*/bin/cargo(?![\w./-])`),
	new RegExp(String.raw`${PREFIX}["']?(?:[^\s"';&|]*/)?cargo-nextest(?![\w./-])`),
	new RegExp(String.raw`${PREFIX}rustup\s+run\s+\S+\s+cargo\b`),
	/\bCARGOQ_(?:HELD|STATE_DIR)=/,
];
const QUEUES = /(?:^|[^\w./-])(?:cargo|just)(?![\w./-])/;

export function review(input: Record<string, unknown>): ToolCallEventResult | undefined {
	const command = input.command;
	if (typeof command !== "string") return;
	if (BYPASS.some(pattern => pattern.test(command))) {
		return {
			block: true,
			reason: "此命令绕过本机 cargo 队列。直接用 `cargo …`（nextest 用 `cargo nextest …`），排队自动进行；`cargoq status` 查看队列。",
		};
	}
	// Services have no deadline, and 0 already means none.
	if (!QUEUES.test(command) || input.name || input.timeout === 0) return;
	if (typeof input.timeout === "number" && input.timeout >= DEADLINE) return;
	return { input: { ...input, timeout: DEADLINE } };
}

export default function cargoQueue(pi: ExtensionAPI) {
	pi.on("tool_call", event => (event.toolName === "bash" ? review({ ...event.input }) : undefined));
}
