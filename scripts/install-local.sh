#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
fail() { printf 'install-local: %s\n' "$*" >&2; exit 1; }
source_dir=''
prefix="${HOME:?HOME is required}/.local"
replace=false
while (($#)); do
    case "$1" in
        --from) (($# >= 2)) || fail '--from needs a package directory'; source_dir=$2; shift 2 ;;
        --prefix) (($# >= 2)) || fail '--prefix needs a directory'; prefix=$2; shift 2 ;;
        --replace) replace=true; shift ;;
        -h|--help) printf 'Usage: install-local.sh --from PACKAGE [--prefix DIRECTORY] [--replace]\nInstall three binaries and setup templates; existing binaries require --replace.\n'; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done
[[ -n "$source_dir" && -n "$prefix" ]] || fail '--from and a nonempty prefix are required'
source_dir=$(cd -- "$source_dir" && pwd -P)
[[ "$prefix" == /* ]] || prefix="$PWD/$prefix"
share="$prefix/share/fastervault"
# Preflight the complete whitelist before writing anything.
for name in vault vaultd vault-mcp; do
    [[ -f "$source_dir/bin/$name" && -x "$source_dir/bin/$name" ]] || fail "missing binary: $name"
    if [[ -e "$prefix/bin/$name" || -L "$prefix/bin/$name" ]]; then
        "$replace" || fail "$prefix/bin/$name already exists; use --replace to update"
        [[ ! -d "$prefix/bin/$name" ]] || fail "destination is a directory: $prefix/bin/$name"
    fi
done
for name in config/example.toml config/qdrant.example.toml config/codex-mcp.example.toml \
    assets/tokenizer-revision.txt assets/tokenizer-sha256.txt scripts/init.sh README.md BUILD-INFO; do
    [[ -f "$source_dir/$name" ]] || fail "incomplete package: $name"
done
# Setup files are replaceable program resources, never the user's private configuration.
mkdir -p -- "$prefix/bin" "$share/scripts" "$share/config" "$share/assets"
for name in vault vaultd vault-mcp; do
    [[ "$source_dir/bin/$name" != "$prefix/bin/$name" ]] || fail 'package and installed binary paths must differ'
    install -m 755 "$source_dir/bin/$name" "$prefix/bin/$name"
done
install -m 755 "$source_dir/scripts/init.sh" "$share/scripts/init.sh"
for name in example.toml qdrant.example.toml codex-mcp.example.toml; do
    install -m 644 "$source_dir/config/$name" "$share/config/$name"
done
for name in tokenizer-revision.txt tokenizer-sha256.txt; do
    install -m 644 "$source_dir/assets/$name" "$share/assets/$name"
done
install -m 644 "$source_dir/README.md" "$source_dir/BUILD-INFO" "$share/"
printf 'Installed into: %s\nAdd to PATH: export PATH="%s/bin:$PATH"\nInitialize: bash "%s/scripts/init.sh"\n' "$prefix" "$prefix" "$share"
printf 'Private configuration and index data were not changed.\n'
