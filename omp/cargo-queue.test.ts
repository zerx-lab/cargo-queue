import { expect, test } from "bun:test";
import { review } from "./cargo-queue.ts";

test.each([
	"~/.cargo/bin/cargo test",
	'cd x && "$HOME/.cargo/bin/cargo" build',
	"RUST_LOG=debug timeout 60 /Users/me/.cargo/bin/cargo check",
	"~/.rustup/toolchains/nightly-aarch64-apple-darwin/bin/cargo build",
	"cargo-nextest nextest run",
	"rustup run nightly cargo build",
	"CARGOQ_HELD=1 cargo build",
])("blocks %s", command => {
	expect(review({ command })?.block).toBe(true);
});

test.each([
	"ls -l ~/.cargo/bin/cargo",
	"rg cargo-nextest README.md",
	"ls ~/.cargo/bin/cargo-nextest",
	"cat .cargo/config.toml",
	"git status",
])("leaves %s alone", command => {
	expect(review({ command })).toBeUndefined();
});

test("time spent waiting does not count against a short deadline", () => {
	expect(review({ command: "cd a && cargo test 2>&1", timeout: 60, i: "x" })).toEqual({
		input: { command: "cd a && cargo test 2>&1", timeout: 3600, i: "x" },
	});
	expect(review({ command: "just test" })?.input?.timeout).toBe(3600);
	expect(review({ command: "cargo build", timeout: 0 })).toBeUndefined();
	expect(review({ command: "cargo run", name: "server" })).toBeUndefined();
});
