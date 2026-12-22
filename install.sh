#!/usr/bin/env bash
# Install the consolidated binary set (ADR 0022) from this workspace
# into ~/.local/bin: the `buran` monolith (+ `bu` alias) and the thin
# `buran-agent`. The deprecated per-crate binaries (buran-hub,
# buran-webui, shell-mcp) are NOT installed — they still exist in the
# repo for one transition cycle, but buran's subcommands replace them.
#
# Upgrading from a pre-0022 install: the old binaries in the target dir
# become stale. `buran`/`bu` are overwritten in place; if you want the
# retired names gone, delete them manually (buran-hub, buran-tui,
# buran-webui, shell-mcp). NOTE: a stale old `buran` next to nothing
# else will fail at first TUI launch with "No such file or directory"
# while it looks for `buran-agent` — this script installs both, which
# is the fix.
#
# The webui embeds the SPA at compile time (rust-embed); the checked-in
# assets/ ship by default. Run `npm ci && npm run build` in
# crates/buran-webui/frontend first if a fresh dashboard is wanted.
set -euo pipefail

dest="${BURAN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"

# Both binaries are [[bin]] targets of the `buran` crate.
cargo build --release --locked -p buran --bin buran --bin buran-agent

install -m 755 target/release/buran "$dest/buran"
echo "installed: $dest/buran"
install -m 755 target/release/buran-agent "$dest/buran-agent"
echo "installed: $dest/buran-agent"

# Short alias, only when it is not already a real file.
if [[ ! -e "$dest/bu" ]]; then
    ln -s buran "$dest/bu"
    echo "installed: $dest/bu -> buran"
fi

# Stale pre-0022 binaries: warn (they shadow nothing the monolith
# needs, but they mislead and keep serving old code if on PATH).
for old in buran-hub buran-tui buran-webui shell-mcp; do
    if [[ -e "$dest/$old" ]]; then
        echo "note: $dest/$old is a retired binary (ADR 0022); consider removing it" >&2
    fi
done

echo "done."
