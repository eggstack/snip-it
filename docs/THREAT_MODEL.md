# Threat Model for snip-it

**Version:** 1.0
**Date:** 2026-07-22
**Status:** Evergreen contract
**Last reviewed:** 2026-10-21

---

## Table of Contents

1. [Purpose and Scope](#1-purpose-and-scope)
2. [Assets](#2-assets)
3. [Trust Boundaries](#3-trust-boundaries)
4. [Threat Actors](#4-threat-actors)
5. [Threat Catalogue](#5-threat-catalogue)
6. [Same-User Attacker Limitations](#6-same-user-attacker-limitations)
7. [Threat-to-Module Mapping](#7-threat-to-module-mapping)
8. [Cryptographic Inventory](#8-cryptographic-inventory)
9. [Open Questions and Future Work](#9-open-questions-and-future-work)

---

## 1. Purpose and Scope

This document defines the security threat model for snip-it, a local-first snippet manager with optional encrypted synchronization. It identifies assets, trust boundaries, threat actors, concrete threats, mitigations, and residual risks. The scope covers the full lifecycle of snippet data: creation, local storage, synchronization, backup, restore, and package-managed updates.

### Design Principles

- **Local-first:** All data lives on disk; sync is optional, and snippet bodies are
  encrypted at rest (see [Boundary 6](#boundary-6-client-to-sync-server) for what
  is and is not covered).
- **No runtime secrets in memory longer than necessary:** API keys are zeroized on drop.
- **Least privilege:** Workers and executors receive only the minimum state they need.
- **Defense in depth:** Atomic writes, file permissions, CRC32 integrity, and TLS all layer together.
- **Transparency:** This document exists so that users and contributors can reason about what snip-it does and does not protect against.

---

## 2. Assets

| Asset | Classification | Storage Location | Synced | Notes |
|-------|---------------|-----------------|--------|-------|
| Snippet commands | Confidential | `snippets.toml`, per-library TOML | Yes (encrypted) | Arbitrary shell content; highest sensitivity |
| Snippet descriptions | Confidential | Same as commands | Yes (encrypted) | Free-text metadata |
| Snippet tags | Internal | Same as commands | Yes (encrypted) | Classification metadata |
| Snippet output | Confidential | Per-library TOML (local-only field) | No | Local-only presentation field, preserved on merge |
| Snippet folders | Internal | Per-library TOML (local-only field) | No | Organizational structure, preserved on merge |
| Snippet favorites | Internal | Per-library TOML (local-only field) | No | User preference, preserved on merge |
| Stable IDs | Internal | Same as commands | Yes (plaintext) | Content-addressed identifiers |
| Timestamps | Internal | Same as commands | Yes (plaintext) | Created/modified metadata |
| Library/index configuration | Internal | `libraries.toml`, `libraries/*.toml` | No (library name only, plaintext) | Library registry and per-library structure are local; only the library name is sent, as a plaintext `library_id` |
| Usage metadata | Internal | `usage.toml` | No | Use count, last-used (never synced) |
| Sync credentials | Secret | OS keychain (key itself); `sync.toml` holds only the `@keychain` marker | No | Bearer token for gRPC auth |
| Credential revisions | Sensitive | `sync.toml` | No | Tracks key rotation state |
| Encryption keys | Secret | Not persisted — derived from the API key | No | Argon2id output; session-scoped, zeroized on drop |
| Derived material | Secret | In-memory | No | Argon2id output, session-scoped |
| Nonces | Secret | Embedded in ciphertext | Yes | 12-byte AES-GCM random nonces |
| Encrypted remote payloads | Confidential | Sync server | Yes | Ciphertext blobs; the server holds the API-key bearer token, so it is not blind to the key |
| Remote metadata | Internal | Sync server | Yes | Plaintext proto fields: `id`, `created_at`, `updated_at`, `device_id`, `deleted` |
| Pending intent | Sensitive | `auto-sync-pending.toml` | No | Coordinates detached worker cycles |
| Durable attempt status | Internal | `auto-sync-status.toml` | No | CRC32-integrity-protected, redacted |
| Lock files | Internal | `*.lock` files in state dir | No | Kernel (`flock`/`LockFileEx`) or owned-record + PID-reclaim ownership |
| Transaction journals | Sensitive | `.transaction/` (`txn-<uuid>.toml`) | No | Crash-recovery state |
| Backups | Confidential | `backups/` | No | SHA-256 checksummed snapshots |
| Logs | Internal | `~/.config/snp/logs/` | No | Structured file-rotated logs |
| Installed binary | N/A | System or user-local path | No | Integrity depends on install method |
| Update channel | N/A | crates.io / Homebrew / verified GitHub binaries | No | `snp`: in-process `eggfetch-core`; `snip-sync`: external `curl`; checksums verified before replace |

---

## 3. Trust Boundaries

Each boundary below represents a transition where data crosses from one trust domain to another. Security properties must be re-evaluated at every boundary.

### Boundary 1: User Input and Imported Files

**Description:** Data entering snip-it from the user or from imported files (e.g., `snp import`).

**Properties:** Arbitrary content from untrusted sources. May contain shell metacharacters, oversized payloads, invalid TOML, path traversal attempts, or symlink/FIFO substitutions.

**Mitigations:** Input validation, TOML parse validation, library-name validation, path traversal rejection, size limits.

### Boundary 2: Editable Local TOML vs. Private Control State

**Description:** User-editable snippet TOML files versus internal control files (lock files, pending intents, status, transaction journals).

**Properties:** Users can hand-edit snippet TOML but should not manually edit control state. Control files use CRC32 integrity (not cryptographic authentication).

**Mitigations:** CRC32 integrity checks, opaque filenames for control state, documentation of editable vs. internal files.

### Boundary 3: OS Keychain vs. Refused Plaintext Storage

**Description:** API keys are stored in the OS keychain. `sync.toml` holds only
the `@keychain` marker, never the key itself. There is **no plaintext
fallback**: if the keychain is unavailable, the save is refused rather than
silently downgraded.

**Properties:** Keychain provides OS-level access control. Refusing the write
means a credential is never persisted in a form any same-user process could
read.

**Mitigations:** Keychain-first strategy with a hard refusal on keychain
failure (`src/config/sync_settings.rs`), backup redaction strips API keys,
zeroize on drop. `SNP_ALLOW_PLAINTEXT_API_KEY` is a **test-only** seam
compiled in under `#[cfg(feature = "test-support")]`; it has no effect in a
production build.

### Boundary 4: Parent CLI to Detached Worker

**Description:** The `snp` parent process spawns a detached worker (`snp auto-sync-worker`).

**Properties:** The worker runs in a separate process group (`setsid()`). Only `--state-dir` is passed in argv. No secrets appear in process titles or command-line arguments.

**Mitigations:** Minimal argv, `setsid()` for process isolation, no secrets in environment or args, kernel-backed lock ownership (`flock`/`LockFileEx`).

### Boundary 5: Detached helper to sync client

**Description:** The detached worker invokes the canonical sync operation directly.

**Properties:** The worker holds the `SyncExecutionLock` for the entire cycle. Network/request waits remain bounded by the sync client.

**Mitigations:** Structural invariant: the helper owns the lock and calls the canonical sync path once per bounded cycle. Retry and request timeouts remain in the client; no child process is supervised.

### Boundary 6: Client to Sync Server

**Description:** The local gRPC client communicates with the snip-sync server.

**Properties:** Snippet *content* is encrypted in transit and at rest — the server stores and relays only ciphertext commands, descriptions, and tags — but the server receives the bearer API key on every request and is therefore **not blind** to content it holds or relays. Snippet *metadata* is plaintext by design: `id`, `created_at`, `updated_at`, `device_id`, and `deleted` are proto fields the server needs for merge ordering and deletion tombstones. `output` is local-only and never leaves the device. Bearer token in gRPC metadata. TLS via `https://` URLs; plaintext `http://` is rejected for non-loopback hosts in the client.

**Mitigations:** AES-256-GCM encryption with random nonces, TLS via `https://`, client-side loopback check rejecting plaintext to non-loopback hosts, `SNIP_SYNC_ALLOW_HTTP` env var overrides the loopback check (loopback hosts are always allowed), server stores Argon2id hashes of API keys (not plaintext).

**Trust boundary note:** the API key itself reaches the server as a `Bearer` token on every request, so the server is not blind to the key it could use to decrypt. The precise trust statement lives in [architecture/encryption.md](../architecture/encryption.md); see [T3](#t3-compromised--malformed-sync-server) for the residual risk.

**Disclosure note:** the server's unauthenticated `/health` endpoint returns its exact version. This is deliberate fleet diagnostics; a version string is not a secret and does not enable an attack by itself, but it lets a caller correlate a deployment with published advisories. Operators who consider that unacceptable should restrict the endpoint at the proxy.

### Boundary 7: Local Archive Restore

**Description:** Restoring from a local backup archive.

**Properties:** Archives may be tampered, corrupted, or contain path traversal payloads. Restore can overwrite current state.

**Mitigations:** SHA-256 checksum verification, path validation in `restore_cmd.rs`, dry-run mode, transaction journals for rollback, backup redaction.

### Boundary 8: Editor/Shell Invocation

**Description:** snip-it invokes the user's configured editor for snippet editing.

**Properties:** The editor path is resolved to an absolute path. No shell execution occurs in the editor invocation path. The editor is passed only the path of the file to edit as an argument.

**Mitigations:** Absolute path resolution for editor, no shell interpretation of editor config, editor receives only the file to edit.

### Boundary 9: Self-Update / Package Manager

**Description:** The installed package is updated through the current installation
method: Homebrew (`brew upgrade`), Cargo (`cargo install --locked`), or a direct
binary download from the GitHub release.

**Properties:** Package registries, formula metadata, the local package manager,
or the GitHub release host may be compromised.

**Mitigations:** A downloaded release binary is verified against the SHA-256
checksum sidecar published beside it before it replaces the installed
executable. Homebrew and Cargo updates are delegated to those tools. No
cryptographic signature is verified — see [Boundary 10](#boundary-10-ci--release-publishing).

### Boundary 10: CI / Release Publishing

**Description:** Build and release pipeline that produces checksummed artifacts (no cryptographic signing).

**Properties:** Compromised CI could inject malicious code.

**Mitigations:** GitHub Actions workflows (actions pinned by version tag, not by commit SHA), SHA-256 checksum sidecars published with each release artifact, code review requirements.

---

## 4. Threat Actors

| Actor | Capability | Motivation | Scope |
|-------|-----------|------------|-------|
| **Malicious file author** | Craft TOML, backup archives, or import payloads | Code execution, data exfiltration, denial of service | Cross-user via shared snippets/libraries |
| **Network attacker (MitM)** | Intercept/modify network traffic | Credential theft, data tampering | Sync connections |
| **Compromised sync server** | Full server-side access | Data access, tampering, denial of service | All synced data |
| **Local co-tenant** | Same-user process execution | Data access, credential theft, lock tampering | Local filesystem |
| **Malicious editor/shell** | Config-file-level control | Code execution at snippet-edit time | Editor invocation |
| **Compromised dependency** | Supply chain control | Arbitrary code execution | Build and runtime |
| **Compromised release infrastructure** | CI/CD pipeline access | Binary replacement, backdoor injection | Self-update channel |
| **Accidental self** | Normal user behavior | Unintended snippet execution | All commands |

---

## 5. Threat Catalogue

### T1: Malicious Pet / TOML / Import File

| Field | Detail |
|-------|--------|
| **Description** | A crafted `.toml` snippet file or imported library contains oversized fields, deeply nested structures, invalid TOML, path traversal sequences, or shell metacharacters in commands. |
| **Attack vector** | User imports a shared library or receives a snippet file from an untrusted source. |
| **Mitigations** | TOML parse validation with strict deserialization; `validate_library_name()` (`src/library/model.rs`) rejects slashes, null bytes, `.`/`..`, a `.toml` suffix, and over-length names; `derive_library_name()` (`src/commands/import_cmd.rs`) reduces an auto-derived library name to ASCII alphanumerics and `-`; 16 MiB cap on the imported source file; import rejects oversized payloads; content is not executed on import. |
| **Residual risk** | Low. A valid TOML file with malicious shell content in a `command` field is by design executable when the user runs it. This is the intended use case. |
| **User responsibility** | Review imported snippets before executing them. Treat snippet commands as you would any shell script from an untrusted source. |
| **Tests / evidence** | `tests/auto_sync_closure.rs`, `tests/local_contracts.rs`. Golden command corpus verifies TOML round-trip fidelity. |
| **Owner / module** | `src/commands/import_cmd.rs`, `src/library/`, `src/utils/toml_helpers.rs` |

### T2: Malicious Backup Archive

| Field | Detail |
|-------|--------|
| **Description** | A backup archive is crafted with path traversal entries (e.g., `../../etc/passwd`), checksum mismatches, or embedded malicious data. |
| **Attack vector** | User restores from an untrusted or corrupted backup file. |
| **Mitigations** | SHA-256 checksum verification against manifest; path validation in `restore_cmd.rs` rejects entries escaping the restore target; dry-run mode available; transaction journals enable rollback; `redact_sync_config` strips API keys from backup content. |
| **Residual risk** | Low. Checksum and path validation prevent most attacks. A backup from a fully compromised source could still contain valid but malicious snippet content (same as T1). |
| **User responsibility** | Only restore backups you created or trust. Use dry-run mode first. |
| **Tests / evidence** | `tests/recovery_integration.rs`. `src/commands/backup_cmd.rs`, `src/commands/restore_cmd.rs` unit tests. |
| **Owner / module** | `src/commands/backup_cmd.rs`, `src/commands/restore_cmd.rs` |

### T3: Compromised / Malformed Sync Server

| Field | Detail |
|-------|--------|
| **Description** | The sync server is compromised, returns malformed responses, or is impersonated. It could attempt to serve crafted encrypted payloads or harvest credentials. |
| **Attack vector** | Server-side compromise, DNS hijacking (with invalid TLS policy), or supply-chain attack on server deployment. |
| **Mitigations** | Snippet *content* is encrypted client-side with AES-256-GCM and random 12-byte nonces, so the server never stores or relays plaintext commands, descriptions, or tags; authentication tag verification on decryption rejects tampered ciphertext. The API key is Argon2id-hashed server-side (server never stores plaintext). TLS required for non-loopback connections. |
| **Residual risk** | Medium. A compromised server *does* learn per-snippet metadata — `id`, `created_at`, `updated_at`, `device_id`, `deleted` — plus record counts and rough payload sizes, because those fields are plaintext proto fields, not envelope headers. It also learns library names and which snippets were deleted when. Because the client sends the API key as a `Bearer` token on every request, a server (or a TLS-terminating proxy) that observes it can re-derive the same Argon2id key and decrypt any payload it holds or relays — the guarantee is transport confidentiality and at-rest obfuscation of snippet bodies, not server-blindness (see [architecture/encryption.md](../architecture/encryption.md)). A party **with** the key can also produce valid ciphertext for any plaintext, so the GCM tag prevents forgery only by parties **without** the key; content integrity against a key holder is not provided. Payload version 1 does not bind ciphertext to a snippet id, so a key-blind party that can move stored ciphertext between rows can make content appear under a different id; version 2 adds that binding and is read-capable but not yet written ([ADR-0002](../plans/adrs/ADR-0002-encryption-payload-identity-binding.md), closing in the security-assurance workstream's M005/M006). Denial of service is possible. |
| **User responsibility** | Verify your sync server URL is correct. Use a trusted server deployment. |
| **Tests / evidence** | `tests/sync_integration.rs`, `tests/sync_contracts.rs`. Encryption unit tests in `src/encryption.rs`. |
| **Owner / module** | `src/sync.rs`, `src/sync_commands.rs`, `src/encryption.rs`, `src/config/` |

### T4: Network Attacker Under Invalid TLS Policy

| Field | Detail |
|-------|--------|
| **Description** | An attacker on the network intercepts sync traffic when TLS is disabled or downgraded. |
| **Attack vector** | `SNIP_SYNC_ALLOW_HTTP=true` or loopback exception used in a non-loopback context; network co-located attacker. |
| **Mitigations** | TLS is enabled when the URL scheme is `https`. The client refuses `http://` connections to non-loopback hosts in `create_tls_channel`; `SNIP_SYNC_ALLOW_HTTP=true` overrides the loopback check for testing. |
| **Residual risk** | Very low. The client-side loopback check, and the server-side transport policy that refuses plaintext transport unless both the gRPC and HTTP listeners bind to loopback, make accidental plaintext use unlikely. A user who deliberately disables TLS for a non-loopback server accepts the risk. |
| **User responsibility** | Ensure the sync server URL uses `https://` for non-loopback hosts. Do not set `SNIP_SYNC_ALLOW_HTTP=true` for non-loopback servers. Use TLS in all production and staging environments. |
| **Tests / evidence** | `src/sync.rs` (TLS enforcement), `tests/sync_integration.rs` (loopback-only HTTP tests). |
| **Owner / module** | `src/sync.rs`, `src/config/` |

### T5: Same-Account Local Process

| Field | Detail |
|-------|--------|
| **Description** | A process running under the same user account reads snippet files, lock files, status, credentials, or other local state. |
| **Attack vector** | Malicious script, browser extension, or co-installed application running as the same user. |
| **Mitigations** | File permissions: `0o600` for sensitive files, `0o700` for directories. Lock acquisition uses an OS kernel lock (`flock`/`LockFileEx`); the lock file additionally records a random nonce, the PID, and the process start token so a recycled PID is not mistaken for the original owner. CRC32 integrity on `auto-sync-status.toml` detects corruption (not cryptographic authentication). API keys are stored in the OS keychain; there is **no plaintext fallback** — a save is refused when the keychain is unavailable. |
| **Residual risk** | **Medium.** A same-user process can read all local files regardless of `0o600` permissions. CRC32 and file permissions detect corruption and reduce accidental exposure but do not authenticate state against a fully compromised user account. See [Section 6: Same-User Attacker Limitations](#6-same-user-attacker-limitations). |
| **User responsibility** | Treat your user account as a security boundary. Be cautious about installing untrusted software that runs under your account. |
| **Tests / evidence** | Lock nonce tests in `src/auto_sync/lock.rs`, status integrity tests in `src/auto_sync/status.rs`. |
| **Owner / module** | `src/utils/atomic.rs`, `src/auto_sync/lock.rs`, `src/auto_sync/status.rs`, `src/config/` |

### T6: Malicious Editor or Shell Config

| Field | Detail |
|-------|--------|
| **Description** | The user's configured editor path is manipulated to execute arbitrary code when snip-it opens a snippet for editing. |
| **Attack vector** | `EDITOR` or `VISUAL` environment variable set to a malicious command; shell rc file manipulation; editor binary replacement. |
| **Mitigations** | Editor path is resolved to an absolute path before invocation. No shell execution occurs in the editor path resolution. snip-it does not invoke the editor through a shell. The editor receives only the file path as an argument. |
| **Residual risk** | Low. If the editor binary itself is compromised, it can act arbitrarily when invoked by any program. This is outside snip-it's control. |
| **User responsibility** | Use a trusted editor. Verify that `EDITOR` / `VISUAL` point to legitimate binaries. |
| **Tests / evidence** | Editor path resolution logic in `src/commands/edit_cmd.rs`, `src/commands/new_cmd.rs`. |
| **Owner / module** | `src/commands/edit_cmd.rs`, `src/commands/new_cmd.rs`, `src/ui/mod.rs` |

### T7: Symlink / FIFO / Device Substitution

| Field | Detail |
|-------|--------|
| **Description** | A file system entry that appears normal is actually a symlink to a sensitive path, a FIFO/pipe, or a device file, used to redirect writes or reads to unintended locations. |
| **Attack vector** | Crafted snippet file or backup entry replaces a config file with a symlink to `/etc/passwd` or similar. |
| **Mitigations** | `validate_target()` in `src/utils/atomic.rs` rejects FIFOs, sockets, and device files. It runs on the `atomic_write_bytes`/`atomic_replace` path (pending markers, durable status, theme files, the `snp select --output-file` target, restore writes, sync writes); the library, config, usage, transaction-journal, and backup-manifest writers use `write_private_atomic()`, which creates the parent directory and renames a `0o600` temp file over the target **without** running `validate_target()`. Temp-file-then-rename pattern prevents partial writes to unintended targets. |
| **Residual risk** | Low. Target validation prevents most substitution attacks on the write paths that run it; the `write_private_atomic()` paths rely on the parent directory's own permissions. Race conditions (TOCTOU) between validation and write are mitigated by the atomic rename pattern. |
| **User responsibility** | Ensure your config directory does not contain unexpected symlinks or special files. |
| **Tests / evidence** | `validate_target()` tests in `src/utils/atomic.rs`. |
| **Owner / module** | `src/utils/atomic.rs` |

### T8: PID Reuse / Stale Locks

| Field | Detail |
|-------|--------|
| **Description** | A lock file from a crashed process is left behind. A new process happens to reuse the same PID, appearing to own the stale lock. |
| **Attack vector** | Process crash during sync cycle; PID recycling by the OS. |
| **Mitigations** | Ownership is decided by the OS kernel lock (`flock`/`LockFileEx`), not by file inspection. The lock file additionally carries a random nonce, the PID, and the process start token (Linux `/proc/<pid>/stat` field 22), so a recycled PID is not mistaken for the original owner. Lock staleness is handled by timeout logic. `STALE_LOCK_THRESHOLD_SECS` was removed (dead code); timeout-based expiry handles stale locks. |
| **Residual risk** | Very low. Kernel lock ownership plus the start-token check prevents PID-reuse false positives. Timeout ensures eventual lock release after crashes. |
| **User responsibility** | None. This is handled transparently. |
| **Tests / evidence** | Lock nonce tests in `src/auto_sync/lock.rs`, `src/auto_sync/execution_lock.rs`. |
| **Owner / module** | `src/auto_sync/lock.rs`, `src/auto_sync/execution_lock.rs` |

### T9: Interrupted Writes / Process Crashes

| Field | Detail |
|-------|--------|
| **Description** | A write to a snippet file, config file, or status file is interrupted mid-write, leaving a corrupted partial file. |
| **Attack vector** | Power loss, OOM kill, `SIGKILL`, or panic during file I/O. |
| **Mitigations** | Atomic write pattern: write to a temporary file in the same directory, then `rename()` to the target path. `rename()` is atomic on POSIX for same-filesystem moves. Durability classes control `fsync` behavior per use case. Transaction journals provide crash recovery for multi-file operations. |
| **Residual risk** | Low. The temp-file-then-rename pattern is the standard approach for crash-safe file writes. The main residual risk is data loss for the in-flight operation, not corruption of existing data. |
| **User responsibility** | None. This is handled transparently. |
| **Tests / evidence** | Atomic write tests in `src/utils/atomic.rs`. Transaction journal tests in `src/transaction.rs`. |
| **Owner / module** | `src/utils/atomic.rs`, `src/transaction.rs` |

### T10: Oversized / Decompression Input

| Field | Detail |
|-------|--------|
| **Description** | An oversized payload is sent to the CLI, sync client, or server, causing excessive memory allocation, disk usage, or denial of service. |
| **Attack vector** | Crafted import file, oversized snippet, malformed gRPC message, or decompression bomb. |
| **Mitigations** | 16 MiB cap on the imported source file and on `snp new --command-stdin` input. gRPC message size limits on both ends: the server sets a 4 MiB decoding limit (`DEFAULT_GRPC_MAX_MESSAGE_SIZE`) and the client enforces a 3.5 MiB upload ceiling (`DEFAULT_CLIENT_REQUEST_CEILING`) under tonic's default 4 MiB receive limit. Import command rejects oversized payloads. Argon2id parameters are bounded (16 MiB memory, 3 iterations, 4 parallelism). |
| **Residual risk** | Low. Size limits prevent most memory exhaustion attacks. Decompression bombs in gRPC payloads are bounded by the message size limits, which tonic applies to the *decoded* length. |
| **User responsibility** | Do not manually craft oversized TOML files or send malformed gRPC messages to your own server. |
| **Tests / evidence** | Size limit tests in `src/commands/import_cmd.rs`, gRPC config in `src/sync.rs`. |
| **Owner / module** | `src/commands/import_cmd.rs`, `src/sync.rs`, `src/encryption.rs` |

### T11: Compromised Package Distribution

| Field | Detail |
|-------|--------|
| **Description** | A package manager installs a malicious or tampered snip-it binary. |
| **Attack vector** | Compromised registry/formula, CI pipeline, or local package-manager metadata. |
| **Mitigations** | Updates go through the current installation method: Homebrew (`brew upgrade`), Cargo (`cargo install --locked`), or a direct GitHub release binary. A downloaded release binary is verified against the SHA-256 checksum sidecar published beside it before it replaces the installed executable. |
| **Residual risk** | Low to moderate. Registry, package-manager, and GitHub-release trust remain external dependencies. The checksum sidecar is fetched from the same release host, so it detects corruption and transport mismatch, not a compromised release. No cryptographic signature is verified. |
| **User responsibility** | Use official registries and review package-manager prompts and metadata. |
| **Tests / evidence** | Install-method detection, release-asset contract, and checksum-parsing tests in `src/update.rs`. |
| **Owner / module** | `src/update.rs` |

### T12: Accidental Execution of Unsafe Snippet

| Field | Detail |
|-------|--------|
| **Description** | A user accidentally executes a snippet with destructive shell content (e.g., `rm -rf /`). |
| **Attack vector** | Selecting the wrong snippet in the TUI, or scripting `snp run` without review. |
| **Mitigations** | Only `snp run` executes snippets. `snp get` retrieves without execution. `snp clip` copies to clipboard without execution. TUI displays command before execution. `--copy` flag available for non-execution output. Exact selectors (`--id`, `--command-exact`) reduce selection errors. |
| **Residual risk** | Medium. The user explicitly chooses to execute. snip-it intentionally does not sandbox or restrict snippet execution (by design for power users). |
| **User responsibility** | Review snippets before executing them. Use `snp get --field command` to inspect before running. |
| **Tests / evidence** | CLI integration tests in `tests/integration.rs`. |
| **Owner / module** | `src/commands/run_cmd.rs`, `src/commands/get_cmd.rs`, `src/commands/clip_cmd.rs` |

### T13: Dependency / Supply-Chain Compromise

| Field | Detail |
|-------|--------|
| **Description** | A crate dependency is compromised, introducing malicious code into the build or runtime. |
| **Attack vector** | Malicious crate publication, typosquatting, maintainer account compromise. |
| **Mitigations** | `cargo audit` and `cargo deny check` enforce advisory and license policy through a blocking CI job (`advisory-gate`) that runs `scripts/check-advisories.sh` on every push and pull request. Suppressions are bare advisory IDs with a rationale block and a removal condition, mirrored in `SECURITY.md`; the script fails if the mirrors disagree. Policy: `docs/SUPPLY_CHAIN_POLICY.md`. Locked builds via `Cargo.lock`. Unknown registries and git sources are denied. Workflow actions are pinned to commit SHAs. |
| **Residual risk** | Low. `cargo-deny` and lockfiles reduce but do not eliminate supply-chain risk. A compromised transitive dependency that passes the advisory gate could still introduce vulnerabilities — the gate only knows published advisories. Malicious code merged upstream *before* an advisory exists is not detected. |
| **User responsibility** | Review dependency changes when updating `Cargo.lock`. Monitor security advisories. |
| **Tests / evidence** | `scripts/check-advisories.sh` (and `--self-test`) is the gate, wired into CI as the `advisory-gate` job. `cargo deny check` is also runnable locally against the same `deny.toml`. |
| **Owner / module** | `Cargo.toml`, `Cargo.lock`, CI configuration. |

### T14: Test Seam Activation in Production Binary

| Field | Detail |
|-------|--------|
| **Description** | Environment variables that control test-only behavior (failpoints, worker suppression, event emission, mutation barriers, plaintext-credential opt-out) could activate in a production build, altering behavior through caller-controlled input. |
| **Attack vector** | A caller (script, CI, or attacker) sets `SNP_TEST_FAILPOINT`, `SNP_SKIP_WORKER_SPAWN`, `SNP_TEST_EVENTS_DIR`, `SNP_TEST_MUTATION_BARRIER_DIR`, `SNP_ALLOW_DIR_FSYNC_FAILURE`, or `SNP_ALLOW_PLAINTEXT_API_KEY` on a production `snp` binary. |
| **Mitigations** | All test seams are gated behind `#[cfg(feature = "test-support")]` at compile time; `test-support` is an optional, non-default feature. Production builds contain no runtime environment checks for these variables — the seam functions are compiled as no-ops. Integration tests use `env!("CARGO_BIN_EXE_snp")` to select the correct feature-enabled binary. A production-seam proof script builds without `test-support` and exercises the failpoint, worker-suppression, dir-fsync, event, and mutation-barrier variables against the production binary, asserting none of them take effect. |
| **Residual risk** | Very low. The compile-time boundary eliminates the class of vulnerability entirely — there is no code path in the production binary that reads these environment variables. |
| **User responsibility** | None. Production builds are immune to test seam activation by construction. |
| **Tests / evidence** | `scripts/ci/test-production-seams.sh` builds and tests the no-feature binary. `#[cfg(not(feature = "test-support"))]` no-op stubs in `src/test_failpoints.rs`, `src/auto_sync/test_events.rs`, `src/auto_sync/schedule.rs`. |
| **Owner / module** | `src/test_failpoints.rs`, `src/auto_sync/test_events.rs`, `src/auto_sync/schedule.rs`, `Cargo.toml` `[features]` table. |

---

## 6. Same-User Attacker Limitations

A process running under the same user account as snip-it has effectively unrestricted access to the user's file system. snip-it's local protections (file permissions, CRC32, kernel lock ownership) are **not** cryptographic authentication mechanisms and do not provide security against a fully compromised user account.

### What Local Protections Do

| Mechanism | Protects Against | Does NOT Protect Against |
|-----------|-----------------|--------------------------|
| `0o600` file permissions | Accidental exposure to other users on a multi-user system; casual file browsing | Any process running as the same user |
| `0o700` directory permissions | Same as above for directories | Same as above |
| CRC32 integrity (`auto-sync-status.toml`) | Accidental corruption, bit rot, partial writes | Intentional modification by a same-user attacker (CRC32 is not a cryptographic MAC) |
| Lock file owner record (PID + process start token + nonce) | Stale lock diagnostics; PID-reuse false positives | Any same-user process — the record is metadata, not an ownership authority |
| Kernel lock ownership (`flock`/`LockFileEx`) | Concurrent acquisition of the same lock by two snp processes | A same-user process that deletes or replaces the lock file, or that closes the descriptor and re-acquires it |

### Design Rationale

snip-it is a local-first tool designed for single-user desktop environments. The primary threat model assumes the user's account is trusted. Local protections are defense-in-depth against accidental corruption and software bugs, not against a hostile local actor. Adding full state authentication (e.g., HMAC-based lock files) would increase complexity without meaningful security gain for the target deployment scenario.

### Recommendation

Users who require protection against local attackers should use full-disk encryption (FileVault, LUKS) and restrict physical access to their machine.

---

## 7. Threat-to-Module Mapping

| Threat | Primary Module(s) | Test Coverage | Residual Risk |
|--------|-------------------|---------------|---------------|
| T1: Malicious Pet/TOML/Import | `import_cmd.rs`, `library/`, `utils/toml_helpers.rs` | `local_contracts` | Low |
| T2: Malicious Backup Archive | `backup_cmd.rs`, `restore_cmd.rs` | `recovery_integration`, unit tests | Low |
| T3: Compromised Sync Server | `sync.rs`, `sync_commands.rs`, `encryption.rs` | `sync_integration`, `sync_contracts` | Medium |
| T4: Network Attacker (TLS) | `sync.rs`, `config/` | `sync_integration` | Very Low |
| T5: Same-Account Local Process | `atomic.rs`, `auto_sync/lock.rs`, `auto_sync/status.rs`, `config/` | Lock/status unit tests | **Medium** |
| T6: Malicious Editor/Shell Config | `edit_cmd.rs`, `new_cmd.rs`, `ui/mod.rs` | Editor resolution tests | Low |
| T7: Symlink/FIFO/Device Substitution | `atomic.rs` | `validate_target()` tests | Low |
| T8: PID Reuse / Stale Locks | `auto_sync/lock.rs`, `auto_sync/execution_lock.rs` | Lock nonce tests | Very Low |
| T9: Interrupted Writes / Crashes | `atomic.rs`, `transaction.rs` | Atomic write tests, transaction tests | Low |
| T10: Oversized/Decompression Input | `import_cmd.rs`, `sync.rs`, `encryption.rs` | Size limit tests | Low |
| T11: Compromised Package Distribution | `update.rs` | Install-method detection, release-asset contract, checksum tests | Low–Medium |
| T12: Accidental Unsafe Execution | `run_cmd.rs`, `get_cmd.rs`, `clip_cmd.rs` | CLI integration tests | **Medium** |
| T13: Dependency/Supply-Chain | `Cargo.toml`, CI config | `scripts/check-advisories.sh` (`cargo audit` + `cargo deny check`), enforced by the blocking `advisory-gate` CI job | Low |
| T14: Test Seam Activation | `test_failpoints.rs`, `test_events.rs`, `schedule.rs` | `test-production-seams.sh`, compile-time cfg gates | Very Low |

---

## 8. Cryptographic Inventory

| Primitive | Parameters | Usage | Location |
|-----------|-----------|-------|----------|
| **Argon2id** | 16 MiB memory, 3 iterations, 4 parallelism, random 16-byte salt per encryption | Key derivation from the API key to an AES-256 key | `src/encryption.rs` |
| **AES-256-GCM** | Random 12-byte nonce, 16-byte auth tag | Symmetric encryption of snippet content (`description`, `command`, `tags`) | `src/encryption.rs` |
| **SHA-256** | Standard | Backup manifest checksums and deterministic IDs | `src/commands/backup_cmd.rs`, `src/library/` |
| **CRC32** | Standard | Integrity check on `auto-sync-status.toml` (not cryptographic) | `src/auto_sync/status.rs` |
| **OS Keychain** | Platform-native | API key storage | `src/config/` |

### Cryptographic Properties

- **Confidentiality:** AES-256-GCM provides confidentiality for snippet *content* (`description`, `command`, `tags`) in the sync payload; the server stores and relays only ciphertext for those fields. The server is not blind to the key, though: it receives the API key as a `Bearer` token on every request. See [architecture/encryption.md](../architecture/encryption.md).
- **Integrity:** AES-GCM auth tags detect ciphertext tampering. CRC32 detects accidental corruption (not intentional modification).
- **Nonce security:** Each encryption operation generates a cryptographically random 12-byte nonce. Nonce reuse is prevented by random generation.
- **Key derivation:** Argon2id with memory-hard parameters resists GPU/ASIC attacks on API-key guessing.
- **No authentication of local state:** File permissions and CRC32 do not provide cryptographic authentication. A same-user attacker can modify local state without detection beyond CRC32 integrity (which is trivially recomputed).

---

## 9. Open Questions and Future Work

| Item | Status | Notes |
|------|--------|-------|
| Full-disk encryption recommendation | Documented | See Section 6 |
| HMAC-based lock file authentication | Deferred | Not justified for single-user desktop threat model |
| Server-side access logging | Not in scope | Server-side concern, not snip-it client |
| Encrypted local at-rest for snippet files | Deferred | Full-disk encryption is the recommended approach; per-file encryption adds complexity with limited benefit when the user account is trusted |
| Supply-chain hardening (e.g., `cargo-vet`) | Potential future work | `cargo-deny` is the current mitigation |

---

*This document is a living artifact. Update it when new threats are identified, mitigations change, or the scope of snip-it evolves.*
