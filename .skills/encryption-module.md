# Encryption Module Skill

## Purpose
Guide agents through working with the encryption module (`src/encryption.rs`).

Deep dive: [`architecture/encryption.md`](../architecture/encryption.md) — payload
format, KDF derivation, cache lifecycle, and the trust-boundary note. This skill
carries only the rules you need while changing code.

## Argon2 Memory Cost

**Location**: `src/encryption.rs`
```rust
const ARGON2_MEMORY_COST_KIB: u32 = 1 << 14; // 16 MiB — OWASP minimum for Argon2id
const ARGON2_TIME_COST: u32 = 3; // 3 iterations — OWASP minimum recommendation
const ARGON2_PARALLELISM: u32 = 4; // 4 threads — matches typical desktop CPU core count
```

Memory cost is `1 << 14` (16 MiB), time cost 3, parallelism 4 (`src/encryption.rs:37-39`).

**WARNING**: Changing Argon2 parameters is a **breaking change**. All existing encrypted snippets would fail to decrypt because the same salt + different parameters produces a different derived key. The payload already carries a 1-byte version header that selects the parameters (`argon2_params_for_version`), so a parameter change must introduce a **new version** with the old parameters retained for reading — never retune an existing version in place. See [`architecture/encryption.md`](../architecture/encryption.md) § Versioning Constraint.

## Key Derivation

```rust
// src/encryption.rs:270-272 — argon2 0.6 inherent `hash_password_into`,
// called with the raw salt bytes (not a base64-encoded salt).
let mut key_bytes = [0u8; 32];
argon2.hash_password_into(api_key.as_bytes(), salt, &mut key_bytes)?;
```

The derived key is wrapped in private `DerivedKey` which implements `Zeroize` + `ZeroizeOnDrop` (`src/encryption.rs:124-125`).
The encrypt path zeroizes via `key.zeroize()` (`src/encryption.rs:330`); the decrypt path
uses `drop(std::mem::take(&mut key))` (`src/encryption.rs:483`). Never `lock().unwrap()` the
key cache directly — use `lock_key_cache()` (`src/encryption.rs:94-102`) with its poison
recovery; `ct_eq` is `#[cfg(test)]`-only, do not re-export.

## Payload Format

```
Base64(Salt[16] + Nonce[12] + Ciphertext[...])
```

- Salt: 16 random bytes (OsRng)
- Nonce: 12 random bytes (OsRng)
- Ciphertext: AES-256-GCM over arbitrary caller-supplied plaintext

### What sync actually encrypts (do not assume the whole record is covered)

`encrypt_snippet` (`src/sync.rs:1523`) encrypts **only** a 3-field
`EncryptedSnippetData { description, command, tags }`, serialized to JSON. The
ciphertext is placed in the proto `command` field; `description` is emptied and
`tags` cleared. The remaining fields travel as **plaintext** proto fields:

| Field | Wire protection |
|-------|-----------------|
| `description`, `command`, `tags` | Encrypted (ciphertext in `command`, `encrypted = true`) |
| `id`, `created_at`, `updated_at`, `device_id`, `deleted` | **Plaintext** |
| `output` | Not in `ProtoSnippet` at all (local-only) |

Full breakdown: [`architecture/encryption.md`](../architecture/encryption.md#what-sync-actually-encrypts).

`decrypt_snippet` (`src/sync.rs:1634`) is the symmetric inverse and returns
unmodified records unchanged when `encrypted == false`. An agent must not
assume the full record is confidential — `device_id` and `updated_at` are
visible to the server and to anyone reading the wire format, which matters
when reasoning about the threat model or about "encrypt more fields" changes.

## API

```rust
// In encryption.rs
pub fn encrypt(api_key: &str, plaintext: &str) -> CryptoResult<String>
pub fn decrypt(api_key: &str, encrypted_data: &str) -> CryptoResult<String>
pub fn clear_key_cache()

// In sync.rs (uses encryption module internally)
pub fn encrypt_snippet(api_key: &str, snippet: &ProtoSnippet) -> SnipResult<ProtoSnippet>
pub fn decrypt_snippet(api_key: &str, proto: &ProtoSnippet) -> SnipResult<ProtoSnippet>
```

## Error Handling

`CryptoError` enum (via `thiserror`):
- `EncryptionFailed` — AES-GCM error
- `DecryptionFailed` — authentication tag mismatch (wrong key or tampered data)
- `KeyDerivationFailed` — Argon2 error
- `InvalidData` — corrupted payload, wrong length, or format errors

**Note**: `CryptoError` integrates with `SnipError` via `impl From<CryptoError> for SnipError` (`src/error.rs:115`). The conversion produces `SnipError::SyncFailure`: `EncryptionFailed` maps to `SyncFailureKind::EncryptionFailed`; all other variants map to `SyncFailureKind::DecryptionFailed` (both classify as `FailureClass::Internal`, so retry policy is preserved).

## Security Properties

- **Confidentiality**: AES-256-GCM
- **Integrity**: GCM auth tag (tested with tampered ciphertext/nonce/salt tests)
- **Key isolation**: The server stores only an Argon2id hash of the API key
  (`snip-sync/src/db.rs:124-145`), never the key itself — plus an 8-character
  base64(SHA-256) prefix used for indexed lookup
  (`snip-sync/src/db.rs:159-164`) — and snippet bodies are stored as
  ciphertext. Note the API key
  **is** transmitted as a `Bearer` token on every request (`src/sync.rs:337-345`),
  so anything observing that token can re-derive the Argon2id key. The guarantee
  is transport + at-rest protection — not server-blindness.
- **Nonce uniqueness**: Random per-encryption via OsRng
- **Salt uniqueness**: Random per-encryption via OsRng

## Key Cache

Derived keys are cached per-session to avoid re-running Argon2id for the same (api_key, salt) pair during sync:

- **Cache**: `KEY_CACHE: LazyLock<Mutex<HashMap<(String, String), DerivedKey>>>` — keyed by `(SHA-256(api_key), base64(salt))`
- **Max size**: `MAX_KEY_CACHE_SIZE = 10_000` entries (~1 MB)
- **Clear**: sync takes an RAII guard `let _key_cache_guard = encryption::key_cache_guard();`
  (`src/encryption.rs:107`, acquired at `src/sync.rs:561`); `KeyCacheGuard::drop` calls `clear_key_cache()`.
  `src/sync_commands.rs` wraps the same call in its own guard
  (`src/sync_commands.rs:43-49`, taken at `src/sync_commands.rs:834`). Neither
  module calls `clear_key_cache()` directly — keep the guard, or an early return
  leaks derived keys for the rest of the process.
- **Zeroize**: Cache entries are zeroized on drain

## Known Limitations

1. Key material persists in AES-GCM cipher key schedule (not zeroized)
2. Retuning an existing payload version's Argon2 parameters breaks all stored
   data — a parameter change needs a new version instead
3. `DerivedKey` implements `Zeroize` but the copy inside `Aes256Gcm` is not zeroized
4. No streaming API — entire plaintext/ciphertext must fit in memory
5. Payload version 2 (id-bound AAD) is **read-only** in this build; the write
   switch is release-gated. Do not document it as an active protection.

## Tests

Tests in `encryption.rs` cover:
- Roundtrip encrypt/decrypt
- Different encryptions produce different output
- Wrong key fails
- Empty string, unicode, large payload (10KB)
- Invalid base64, truncated payload
- Tampered ciphertext, nonce, salt
- Cache-key uniqueness (same key → same hash, different keys → different hashes)
