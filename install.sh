#!/usr/bin/env bash
# Install release binaries from this workspace into ~/.local/bin.
# Note: the webui embeds the SPA at compile time (rust-embed); run
# `npm ci && npm run build` in crates/buran-webui/frontend first if a
# fresh dashboard is wanted — otherwise the checked-in fallback ships.
set -euo pipefail

dest="${BURAN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"

cargo build --release --locked

for bin in buran buran-tui buran-hub buran-webui shell-mcp; do
    if [[ -f "target/release/$bin" ]]; then
        install -m 755 "target/release/$bin" "$dest/$bin"
        echo "installed: $dest/$bin"
    else
        echo "warning: target/release/$bin not found, skipping" >&2
    fi
done

echo "done."
