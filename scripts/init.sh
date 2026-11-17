#!/usr/bin/env bash
set -euo pipefail
umask 077
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
fail() { printf 'init: %s\n' "$*" >&2; exit 1; }
config_dir="${XDG_CONFIG_HOME:-${HOME:?HOME is required}/.config}/fastervault"
while (($#)); do
    case "$1" in
        --config-dir) (($# >= 2)) || fail '--config-dir needs a directory'; config_dir=$2; shift 2 ;;
        -h|--help) printf 'Usage: init.sh [--config-dir DIRECTORY]\nPrepare the pinned tokenizer and copy missing local configuration templates.\n'; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done
[[ -n "$config_dir" ]] || fail 'configuration directory must not be empty'
revision=$(cat "$root/assets/tokenizer-revision.txt")
expected=$(cat "$root/assets/tokenizer-sha256.txt")
[[ "$revision" =~ ^[0-9a-f]{40}$ && "$expected" =~ ^[0-9a-f]{64}$ ]] || fail 'invalid tokenizer metadata'
checksum() {
    if command -v shasum >/dev/null 2>&1; then shasum -a 256 -- "$1" | awk '{print $1}'
    elif command -v sha256sum >/dev/null 2>&1; then sha256sum -- "$1" | awk '{print $1}'
    else fail 'install shasum or sha256sum first'; fi
}
if [[ ${FASTERVAULT_TOKENIZER+x} ]]; then
    target=$FASTERVAULT_TOKENIZER
elif [[ ${XDG_CACHE_HOME+x} ]]; then
    target="${XDG_CACHE_HOME:+$XDG_CACHE_HOME/}fastervault/$revision/tokenizer.json"
elif [[ ${HOME+x} ]]; then
    target="${HOME:+$HOME/}.cache/fastervault/$revision/tokenizer.json"
else
    target=".fastervault-dev/cache/fastervault/$revision/tokenizer.json"
fi
[[ -n "$target" ]] || fail 'FASTERVAULT_TOKENIZER must not be empty'
[[ ! -d "$target" ]] || fail 'tokenizer path is a directory'
temporary=''
cleanup() { [[ -z "$temporary" ]] || rm -f -- "$temporary"; }
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if [[ -f "$target" && "$(checksum "$target")" == "$expected" ]]; then
    printf 'Tokenizer already initialized: %s\n' "$target"
else
    command -v curl >/dev/null 2>&1 || fail 'curl is required'
    mkdir -p -- "$(dirname -- "$target")"
    temporary=$(mktemp "${target}.download.XXXXXX")
    curl --fail --location --silent --show-error --max-time 180 \
        --proto '=https' --proto-redir '=https' \
        --output "$temporary" \
        "https://huggingface.co/intfloat/multilingual-e5-small/resolve/$revision/tokenizer.json"
    [[ "$(checksum "$temporary")" == "$expected" ]] || fail 'tokenizer checksum mismatch; cache left unchanged'
    # The checksum pins the exact asset parsed by the daemon; never publish partial data.
    mv -f -- "$temporary" "$target"
    temporary=''
    printf 'Tokenizer initialized: %s\n' "$target"
fi
mkdir -p -- "$config_dir"
copy_missing() {
    local source=$1 destination=$2
    if [[ -e "$destination" || -L "$destination" ]]; then
        printf 'Kept existing file: %s\n' "$destination"
    else
        # Noclobber also protects a file created by another initializer.
        if (set -o noclobber; cat "$source" > "$destination") 2>/dev/null; then
            chmod 600 "$destination"
            printf 'Created template: %s\n' "$destination"
        else
            fail "cannot create configuration template: $destination"
        fi
    fi
}
copy_missing "$root/config/example.toml" "$config_dir/vaultd.local.toml"
copy_missing "$root/config/qdrant.example.toml" "$config_dir/qdrant.local.toml"
copy_missing "$root/config/codex-mcp.example.toml" "$config_dir/codex-mcp.example.toml"
printf 'Edit the local templates before starting vaultd. No daemon, index or model request was started.\n'
