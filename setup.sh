#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
fail() { printf 'setup: %s\n' "$*" >&2; exit 1; }
build_only=false
replace=false
prefix="${HOME:-}/.local"
config_dir="${XDG_CONFIG_HOME:-${HOME:-}/.config}/fastervault"
temporary=''
usage() {
    cat <<'HELP'
Usage: ./setup.sh [--prefix DIRECTORY] [--config-dir DIRECTORY] [--replace]
       ./setup.sh --build-only

Default: build three native release binaries, prepare the pinned tokenizer,
install into ~/.local, and create missing local configuration templates.
--replace updates existing binaries; private configuration is always preserved.
--build-only compiles without installing, downloading assets or creating config.
Credentials and vault paths must be filled in manually; see README.md.
HELP
}
while (($#)); do
    case "$1" in
        --build-only) build_only=true; shift ;;
        --replace) replace=true; shift ;;
        --prefix) (($# >= 2)) || fail '--prefix needs a directory'; prefix=$2; shift 2 ;;
        --config-dir) (($# >= 2)) || fail '--config-dir needs a directory'; config_dir=$2; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done
[[ "$(uname -s)" == Darwin ]] || fail 'this setup currently supports macOS only'
command -v cargo >/dev/null 2>&1 || fail 'Rust/Cargo is required; install it from https://rustup.rs and load ~/.cargo/env'
command -v rustc >/dev/null 2>&1 || fail 'rustc is required; load ~/.cargo/env after installing Rust'
command -v xcrun >/dev/null 2>&1 && xcrun --find clang >/dev/null 2>&1 \
    || fail 'Xcode Command Line Tools are required; run xcode-select --install'
if ! "$build_only"; then
    [[ -n "${HOME:-}" ]] || fail 'HOME is required for local setup'
    [[ -n "$prefix" && -n "$config_dir" ]] || fail 'prefix and configuration directory must not be empty'
    [[ "$prefix" == /* ]] || prefix="$PWD/$prefix"
    [[ "$config_dir" == /* ]] || config_dir="$PWD/$config_dir"
    command -v curl >/dev/null 2>&1 || fail 'curl is required to download the tokenizer'
    command -v shasum >/dev/null 2>&1 || command -v sha256sum >/dev/null 2>&1 \
        || fail 'shasum or sha256sum is required'
    for name in vault vaultd vault-mcp; do
        if [[ -e "$prefix/bin/$name" || -L "$prefix/bin/$name" ]]; then
            "$replace" || fail "$prefix/bin/$name already exists; rerun ./setup.sh --replace to update"
            [[ ! -d "$prefix/bin/$name" ]] || fail "binary destination is a directory: $prefix/bin/$name"
        fi
    done
fi

build_binaries() {
    host=$(rustc -vV | awk '/^host:/ {print $2}')
    [[ "$host" == *-apple-darwin ]] || fail 'the active Rust host must be a native macOS target'
    # Resolve a relative Cargo target directory from the repository, just as Cargo does.
    target_dir=${CARGO_TARGET_DIR:-"$root/target"}
    [[ "$target_dir" == /* ]] || target_dir="$root/$target_dir"
    (cd -- "$root"; cargo build --workspace --release --bins --locked --target "$host")
    binary_dir="$target_dir/$host/release"
    for name in vault vaultd vault-mcp; do
        [[ -f "$binary_dir/$name" && -x "$binary_dir/$name" ]] || fail "missing release binary: $name"
    done
    printf 'Built native binaries: %s\n' "$binary_dir"
}
checksum() {
    if command -v shasum >/dev/null 2>&1; then shasum -a 256 -- "$1" | awk '{print $1}'
    else sha256sum -- "$1" | awk '{print $1}'; fi
}
cleanup() { [[ -z "$temporary" ]] || rm -f -- "$temporary"; }
initialize_tokenizer() {
    local revision expected target
    revision=$(cat "$root/assets/tokenizer-revision.txt")
    expected=$(cat "$root/assets/tokenizer-sha256.txt")
    [[ "$revision" =~ ^[0-9a-f]{40}$ && "$expected" =~ ^[0-9a-f]{64}$ ]] || fail 'invalid tokenizer metadata'
    if [[ ${FASTERVAULT_TOKENIZER+x} ]]; then
        target=$FASTERVAULT_TOKENIZER
    elif [[ ${XDG_CACHE_HOME+x} ]]; then
        target="${XDG_CACHE_HOME:+$XDG_CACHE_HOME/}fastervault/$revision/tokenizer.json"
    else
        target="${HOME:+$HOME/}.cache/fastervault/$revision/tokenizer.json"
    fi
    # Resolve overrides from the caller's directory, not from a Cargo subprocess.
    [[ -n "$target" && ! -d "$target" ]] || fail 'tokenizer path is empty or a directory'
    if [[ -f "$target" && "$(checksum "$target")" == "$expected" ]]; then
        printf 'Tokenizer already initialized: %s\n' "$target"
        return
    fi
    mkdir -p -- "$(dirname -- "$target")"
    temporary=$(mktemp "${target}.download.XXXXXX")
    curl --fail --location --silent --show-error --max-time 180 \
        --proto '=https' --proto-redir '=https' --output "$temporary" \
        "https://huggingface.co/intfloat/multilingual-e5-small/resolve/$revision/tokenizer.json"
    [[ "$(checksum "$temporary")" == "$expected" ]] || fail 'tokenizer checksum mismatch; cache left unchanged'
    mv -f -- "$temporary" "$target"
    temporary=''
    printf 'Tokenizer initialized: %s\n' "$target"
}
install_binaries() {
    local name share
    share="$prefix/share/fastervault"
    mkdir -p -- "$prefix/bin" "$share"
    for name in vault vaultd vault-mcp; do
        [[ "$binary_dir/$name" != "$prefix/bin/$name" ]] || fail 'build and installed binary paths must differ'
        install -m 755 "$binary_dir/$name" "$prefix/bin/$name"
    done
    install -m 644 "$root/README.md" "$root/README.zh-CN.md" "$share/"
    printf 'Installed binaries: %s/bin\n' "$prefix"
}
copy_missing() {
    local source=$1 destination=$2
    if [[ -e "$destination" || -L "$destination" ]]; then
        printf 'Kept existing configuration: %s\n' "$destination"
    elif (set -o noclobber; cat "$source" > "$destination") 2>/dev/null; then
        chmod 600 "$destination"
        printf 'Created template: %s\n' "$destination"
    else
        fail "cannot create configuration template: $destination"
    fi
}
initialize_config() {
    mkdir -p -- "$config_dir"
    copy_missing "$root/config/example.toml" "$config_dir/vaultd.local.toml"
    copy_missing "$root/config/qdrant.example.toml" "$config_dir/qdrant.local.toml"
    copy_missing "$root/config/codex-mcp.example.toml" "$config_dir/codex-mcp.example.toml"
}

build_binaries
if "$build_only"; then
    printf 'Build-only complete; nothing was installed or initialized.\n'
    exit 0
fi
umask 077
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
initialize_tokenizer
install_binaries
initialize_config
printf '\nSetup complete. Add this to your shell if needed:\n  export PATH=%q:"$PATH"\n' "$prefix/bin"
printf '\nEdit the templates in %s (vault/data paths and credentials). Then start:\n  ' "$config_dir"
printf '%q --config %q --qdrant-config %q\n' "$prefix/bin/vaultd" "$config_dir/vaultd.local.toml" "$config_dir/qdrant.local.toml"
printf 'No daemon, indexing or model request was started. See README.md for usage.\n'
