#!/usr/bin/env bash
# Install release binaries from this workspace into ~/.local/bin.
set -euo pipefail

dest="${BURAN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"

cargo build --release --locked

# Guard against stale artifacts: the built binary must embed a marker
# string from the CURRENT source tree. When cargo silently skips a
# rebuild (foreign target dir, clock skew), this fails the install
# instead of shipping old code — this has shipped stale buran-tui
# binaries twice (Dec 2026 reports).
marker="ADR 0016"
if ! grep -q "$marker" target/release/buran-tui; then
    echo "error: target/release/buran-tui is stale (missing '$marker'); remove target/ and rebuild" >&2
    exit 1
fi

for bin in buran buran-tui shell-mcp; do
    if [[ -f "target/release/$bin" ]]; then
        install -m 755 "target/release/$bin" "$dest/$bin"
        echo "installed: $dest/$bin"
    else
        echo "warning: target/release/$bin not found, skipping" >&2
    fi
done

echo "done."
