#!/usr/bin/env bash
# Install release binaries from this workspace into ~/.local/bin.
set -euo pipefail

dest="${BURAN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"

cargo build --release

for bin in buran buran-tui shell-mcp; do
    if [[ -f "target/release/$bin" ]]; then
        install -m 755 "target/release/$bin" "$dest/$bin"
        echo "installed: $dest/$bin"
    else
        echo "warning: target/release/$bin not found, skipping" >&2
    fi
done

echo "done."
