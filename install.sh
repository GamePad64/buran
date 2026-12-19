#!/usr/bin/env bash
# Install release binaries from this workspace into ~/.local/bin.
set -euo pipefail

dest="${BURAN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"

# The webui embeds the built SPA at compile time (rust-embed on
# crates/buran-webui/assets/): the frontend must be built BEFORE the
# cargo build, or the installed binary ships a dashboard-less shell.
# Skipped when node/npm are absent — the rest still installs, and a
# stale assets/ dir (checked-in fallback) is embedded instead.
if command -v npm >/dev/null 2>&1; then
    (cd crates/buran-webui/frontend && npm ci && npm run build)
else
    echo "warning: npm not found — buran-webui will be built with the stale/fallback SPA assets" >&2
fi

cargo build --release --locked

# Guard against stale artifacts — this has shipped old buran-tui binaries
# three times (Dec 2026): cargo considered a foreign target/ fresh while
# the installed binary predates the fixes. The artifact must be NEWER
# than every source file in the workspace; otherwise rebuild is forced.
bins=(buran buran-tui buran-hub buran-webui)
for bin in "${bins[@]}"; do
    artifact="target/release/$bin"
    [[ -f "$artifact" ]] || continue
    newest_src=$(find crates -name '*.rs' -newer "$artifact" | head -1)
    if [[ -n "$newest_src" ]]; then
        echo "error: $artifact is older than $newest_src — forcing rebuild" >&2
        cargo build --release
        newest_src=$(find crates -name '*.rs' -newer "$artifact" | head -1)
        if [[ -n "$newest_src" ]]; then
            echo "error: $artifact is STILL older than $newest_src after rebuild; remove target/ and retry" >&2
            exit 1
        fi
    fi
done

for bin in "${bins[@]}" shell-mcp; do
    if [[ -f "target/release/$bin" ]]; then
        install -m 755 "target/release/$bin" "$dest/$bin"
        echo "installed: $dest/$bin"
    else
        echo "warning: target/release/$bin not found, skipping" >&2
    fi
done

echo "done."
