#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
fail() { printf 'build-local: %s\n' "$*" >&2; exit 1; }
output="$root/dist/fastervault-local"
while (($#)); do
    case "$1" in
        --output) (($# >= 2)) || fail '--output needs a directory'; output=$2; shift 2 ;;
        -h|--help) printf 'Usage: build-local.sh [--output DIRECTORY]\nBuild and package the three native release binaries. Output must not exist.\n'; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done
[[ -n "$output" ]] || fail 'output must not be empty'
[[ ! -e "$output" && ! -L "$output" ]] || fail "output already exists; choose a new --output directory: $output"
# Resolve relative output before changing to the repository directory.
[[ "$output" == /* ]] || output="$PWD/$output"
command -v cargo >/dev/null 2>&1 || fail 'cargo is required'
command -v rustc >/dev/null 2>&1 || fail 'rustc is required'
host=$(rustc -vV | awk '/^host:/ {print $2}')
[[ -n "$host" ]] || fail 'cannot determine the native Rust target'
cd -- "$root"
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
[[ "$target_dir" == /* ]] || target_dir="$root/$target_dir"
cargo build --workspace --release --bins --locked --target "$host"
mkdir -p -- "$(dirname -- "$output")"
staging=$(mktemp -d "${output}.tmp.XXXXXX")
cleanup() { [[ -z "$staging" ]] || rm -rf -- "$staging"; }
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -p -- "$staging/bin" "$staging/scripts" "$staging/config" "$staging/assets"
for name in vault vaultd vault-mcp; do
    [[ -x "$target_dir/$host/release/$name" ]] || fail "missing release binary: $name"
    cp -- "$target_dir/$host/release/$name" "$staging/bin/$name"
done
# Whitelist package contents: never copy a configuration directory wholesale.
for name in example.toml qdrant.example.toml codex-mcp.example.toml; do
    cp -- "$root/config/$name" "$staging/config/$name"
done
for name in init.sh install-local.sh; do cp -- "$root/scripts/$name" "$staging/scripts/$name"; done
cp -- "$root/assets/tokenizer-revision.txt" "$root/assets/tokenizer-sha256.txt" "$staging/assets/"
cp -- "$root/README.md" "$staging/README.md"
{
    printf 'Target: %s\n' "$host"
    rustc --version
    if command -v git >/dev/null 2>&1; then git -C "$root" rev-parse HEAD 2>/dev/null || true; fi
} > "$staging/BUILD-INFO"
# Recheck after compilation; never intentionally replace an existing package.
[[ ! -e "$output" && ! -L "$output" ]] || fail "output appeared during the build: $output"
mv -- "$staging" "$output"
staging=''
printf 'Local package: %s\nInstall: bash "%s/scripts/install-local.sh" --from "%s"\n' "$output" "$output" "$output"
