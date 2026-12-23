set shell := ["bash", "-euo", "pipefail", "-c"]

root := justfile_directory()
manifest := root / "Cargo.toml"
bin := home_directory() / ".local/bin"
extensions := home_directory() / ".omp/agent/extensions"

default:
    @just --list

# Install cargoq, put its `cargo` in front of the real one, and add the omp extension.
install:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release --manifest-path "{{manifest}}"
    if [[ -e "{{bin}}/cargo" && "$(readlink "{{bin}}/cargo")" != cargoq ]]; then
        echo "{{bin}}/cargo exists and is not ours" >&2
        exit 1
    fi
    target=$(cargo metadata --manifest-path "{{manifest}}" --format-version 1 --no-deps | jq -r .target_directory)
    mkdir -p "{{bin}}" "{{extensions}}"
    # Rename into place: runs that are waiting keep the old file.
    cp "$target/release/cargoq" "{{bin}}/.cargoq.new"
    mv -f "{{bin}}/.cargoq.new" "{{bin}}/cargoq"
    ln -sfn cargoq "{{bin}}/cargo"
    cp "{{root}}/omp/cargo-queue.ts" "{{extensions}}/cargo-queue.ts"

# Back to plain cargo.
uninstall:
    rm -f "{{bin}}/cargo" "{{bin}}/cargoq" "{{extensions}}/cargo-queue.ts"

check:
    cargo clippy --all-targets --manifest-path "{{manifest}}" -- -D warnings

test:
    cargo test --manifest-path "{{manifest}}"
    bun test "{{root}}/omp"
