#!/usr/bin/env bash
# scripts/check.sh — focused developer verification before pushing.
#
# This is the authoritative check list used by both local developers
# and Linux CI. It runs the lockfile check, fmt, clippy, unit tests, and a
# focused set of fast integration tests. Deep crash, restore, manifest, and
# protocol suites belong in scripts/release-check.sh.
#
# The lockfile check runs first: `cargo metadata --locked` fails when a
# manifest changed without a regenerated Cargo.lock, instead of letting a later
# cargo step silently re-resolve and rewrite it.
#
# Clippy compiles the workspace, so no standalone `cargo build` is needed.
# Clippy uses default production features; test-only code is linted through
# targets that explicitly enable test-support or test-helpers.
# Unit tests are parallel-safe (each uses an isolated TempDir).
set -euo pipefail

echo "=== Lockfile matches the manifests ==="
cargo metadata --locked --format-version 1 >/dev/null

echo "=== Installer contract ==="
bash scripts/tests/installers.sh

echo "=== Format check ==="
cargo fmt --all -- --check

echo "=== Clippy ==="
cargo clippy --workspace --all-targets -- -D warnings

echo "=== Unit tests ==="
cargo test --workspace --lib
cargo test --bin snp --features test-support

echo "=== Platform smoke ==="
cargo test --test platform_smoke --features test-support

echo "=== Architecture boundaries ==="
cargo test --test architecture --features test-support

echo "=== Destination permissions ==="
cargo test --test destination_permissions --features test-support

echo "=== Single-helper auto-sync contracts ==="
cargo test --test auto_sync_closure --features test-support

echo "=== Auto-sync concurrency ==="
cargo test --test auto_sync_concurrency --features test-support -- --test-threads=1

echo "=== Multi-batch sync contracts ==="
cargo test --test sync_multibatch --features test-support -- --test-threads=1

echo "=== Restore manifest gate ==="
cargo test --test restore_manifest_gate --features test-support

echo "=== Search parity (get --query / list --filter / MCP snippets_search) ==="
cargo test --test selector_search_parity --features test-support

echo "=== CLI surface compatibility (snp data mirror + aliases) ==="
cargo test --test cli_surface_compat

echo "=== snip-sync HTTP socket contracts ==="
cargo build -p snip-sync --bin snip-sync
cargo test --test snip_sync_lifetime -- --test-threads=1

echo "=== All checks passed ==="
