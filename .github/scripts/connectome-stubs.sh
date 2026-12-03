#!/usr/bin/env bash
# Provision stub manifests for the sibling connectome crates so that
# `cargo metadata` (and therefore every cargo command) resolves without a
# real sibling checkout. The stubs are never compiled: every buran crate
# gates its sibling dependencies behind the `connectome` feature (default
# on locally, forced off in CI), and cargo rejects missing *optional* path
# deps at manifest-load time regardless (ADR 0016, "CI strategy").
#
# The stub crate names and versions must match what buran-connectome's
# [features] section references; the source files are empty because the
# feature is off. The sibling connectome repo itself is local-only (no
# public remote), so CI cannot check it out — this is the whole reason the
# stubs exist.
set -euo pipefail

dir="${1:-../../connectome/connectome}"
mkdir -p "$dir/crates"

for crate in connectome-runtime connectome-node connectome-session connectome-crypto; do
    mkdir -p "$dir/crates/$crate/src"
    cat > "$dir/crates/$crate/Cargo.toml" <<EOF
[package]
name = "$crate"
version = "0.0.0"
edition = "2021"
EOF
    : > "$dir/crates/$crate/src/lib.rs"
done

echo "connectome stubs provisioned at $dir"
