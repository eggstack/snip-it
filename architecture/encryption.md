# Encryption

[← Back to Overview](overview.md)

## Overview

Encrypted sync for snippet bodies (`src/encryption.rs`, 418 lines,
sync-client layer). Snippet **bodies** are encrypted with the user's API key
before transmission; the server stores and relays only ciphertext for those
fields. Key derivation uses Argon2id; bulk encryption uses AES-256-GCM.

> **Trust boundary — read this before calling it "end-to-end".** The API key
> *does* leave the client: it is sent as `Bearer <api_key>` in the gRPC
> `authorization` metadata on every request (`src/sync.rs:332-350`), and the
> server reads it from there (`snip-sync/src/lib.rs:63-76`). The server stores
> only an Argon2 hash of the key in `users.api_key`, so it cannot recover the
> key from the database — but anything that can observe the bearer token (the
> server process itself, a TLS-terminating proxy, a request log) can re-derive
> the same Argon2id key and decrypt any payload it holds or relays. The
> protection this design actually provides is **transport confidentiality and
> at-rest obfuscation of snippet bodies**, not server-blindness.

**Scope boundary — what is *not* encrypted.** `encrypt_snippet`
(`src/sync.rs:1523`) encrypts only
`EncryptedSnippetData { description, command, tags }`
(`src/sync.rs:353-357`), serialized as JSON and placed in the proto `command`
field. The routing and bookkeeping fields `id`, `created_at`, `updated_at`,
`device_id`, and `deleted` are sent as **plaintext** proto fields — the server
needs them for merge ordering and deletion tombstones. `output` is not in
`ProtoSnippet` at all (local-only). So "the server never sees plaintext" means
snippet *content* is not stored or relayed in the clear, not snippet
*metadata*; do not assume `device_id` or `updated_at` are confidential.

The merge, conflict resolution, and library-orchestration logic live in
[sync.md](sync.md); the config and keychain plumbing live in
[config.md](config.md).

## Security Model

| Component | Algorithm | Details |
|-----------|-----------|---------|
| Encryption | AES-256-GCM | Authenticated encryption, 256-bit key, 16-byte tag |
| Key Derivation | Argon2id v0x13 | From API key + random 16-byte salt |
| Nonce | Random 12 bytes | Per-encryption via `Nonce::generate()` (OsRng) |
| Salt | Random 16 bytes | Per-encryption via `OsRng` |
| Payload encoding | Base64 (STANDARD) | `magic‖version‖salt‖nonce‖ciphertext` concatenated |

### Argon2id Parameters — `src/encryption.rs:59-61`

```rust
const ARGON2_MEMORY_COST_KIB: u32 = 1 << 14; // 16 MiB — OWASP minimum for Argon2id
const ARGON2_TIME_COST: u32 = 3; // 3 iterations — OWASP minimum recommendation
const ARGON2_PARALLELISM: u32 = 4; // 4 threads — matches typical desktop CPU core count
```

Output is always 32 bytes: `Params::new(ARGON2_MEMORY_COST_KIB,
ARGON2_TIME_COST, ARGON2_PARALLELISM, Some(32))` with
`hash_password_into` over the raw salt bytes
(`src/encryption.rs:71-80`).

## Encrypted Payload Format

```
┌──────────┬──────────┬─────────────────────────┐
│ Salt(16) │ Nonce(12)│ Ciphertext (+ 16B tag)  │
└──────────┴──────────┴─────────────────────────┘
          Base64 encoded (STANDARD)
```

```rust
// src/encryption.rs
pub struct EncryptedPayload {
    pub version: u8,         // payload layout version (0 = legacy, unversioned)
    pub salt: Vec<u8>,       // 16 bytes
    pub nonce: Vec<u8>,      // 12 bytes
    pub ciphertext: Vec<u8>, // AES-GCM output + auth tag
}
impl EncryptedPayload {
    pub fn to_base64(&self) -> String;
    pub fn from_base64(data: &str) -> CryptoResult<Self>;
}
```

`to_base64` writes `magic(8) ‖ version(1) ‖ salt ‖ nonce ‖ ciphertext`. The
8-byte magic (`SNIP-PAY`) is long enough that a legacy payload — whose first
bytes are random salt — cannot be mistaken for a versioned one.

`from_base64` accepts **all three** layouts: a payload that starts with the
magic is parsed as versioned (versions 1 and 2 are accepted; an unknown version
is rejected with `InvalidData("Unsupported payload version …")`), anything else
is parsed as the legacy unversioned layout (version 0). It rejects payloads
shorter than 28 bytes (`SALT_SIZE + NONCE_SIZE`) with
`InvalidData("Data too short")`, and non-base64 input with
`InvalidData("Failed to decode base64: …")`.

### Payload versions and identity binding

| Version | Header | AAD | Written by this build | Read by this build |
|---------|--------|-----|-----------------------|--------------------|
| 0 | none (`salt ‖ nonce ‖ ct`) | none | no | yes |
| 1 | `magic ‖ 1` | none | **yes** | yes |
| 2 | `magic ‖ 2` | snippet id | no | yes |

Version 2 authenticates the snippet id as AES-GCM associated data:

```text
AAD = b"snip-payload-v2\0" ‖ u32_le(id.len()) ‖ id.as_bytes()
```

The domain tag separates this use from any future AAD use, and the length
prefix removes concatenation ambiguity (`("ab", "c")` must not hash like
`("a", "bc")`). AAD is public data: it adds no key material and is never
logged.

Because the AAD is authenticated, a ciphertext sealed for one snippet fails the
tag check when presented under another id. The failure is a plain
`DecryptionFailed` — the same shape as a wrong key — so the error does not
reveal which of the two was wrong. The sync pull path
(`decrypt_snippet`, `src/sync.rs`) supplies the proto row's `id`, and a
substituted row is counted in `server_decrypt_failed_count` and reported in
`skipped_ids` rather than aborting the library.

**Write path.** This build writes version 1 only. Version 2 read support is the
first phase of a two-phase rollout; the write switch is a separate,
release-gated milestone, because a client that only understands version 1 skips
every version-2 payload. `decrypt` (the identity-less entry point) is compiled
for test builds only and rejects version 2 explicitly, so no production caller
can decrypt a bound payload without supplying its identity.

The key cache is keyed by `(hashed api_key, base64(salt), version)`, so the
version-2 read path does not disturb version-1 caching or add KDF work: AAD
does not affect key derivation.

## Key Derivation

```rust
fn derive_key(api_key: &str, salt: &[u8], version: u8) -> CryptoResult<DerivedKey>
```

1. Select the Argon2id parameters for the payload version
   (`argon2_params_for_version`); an unknown version is an error. Versions 0, 1,
   and 2 all use the same parameters — only the AAD differs.
2. Build the cache key `(SHA-256(api_key) hex, base64(salt), version)`; return
   a clone on a hit (`hash_api_key`). The version is part of the key because a
   future version may use the same salt with different KDF parameters.
3. Run Argon2id with the fixed parameters above into `[u8; 32]`.
4. Insert into the session cache (10 000-entry cap, evict-half on overflow)
   and return a `DerivedKey`, zeroizing the stack buffer.

`DerivedKey` is `Zeroize + ZeroizeOnDrop + Default`; callers explicitly
`zeroize()` / `drop(mem::take(&mut key))` after use. Cache keys hash the API key
with the full SHA-256 digest so one user's entry can never collide with
another's.

### Versioning Constraint

The payload format carries a **version byte and, through it, a KDF
identifier**: `magic ‖ version ‖ salt ‖ nonce ‖ ciphertext`. The salt is
stored in the clear but the parameters are not, so the version selects them
(`argon2_params_for_version`). Changing an Argon2 parameter therefore
requires a **new version**, not a change to the existing one — the payloads
written under the old version keep decrypting. Never retune the parameters of
an existing version in place.

The pre-magic layout (`salt ‖ nonce ‖ ciphertext`, version `0`) is still
readable: `from_base64` detects the missing magic and parses it with the
parameters of version 1, which are the parameters it was written with.

The same applies to the AES-256-GCM construction and the 12-byte nonce size
(`src/encryption.rs:152-154`): changing either invalidates stored data.

## Encrypt / Decrypt — `src/encryption.rs:207-273`

```rust
pub fn encrypt(api_key: &str, plaintext: &str) -> CryptoResult<String>   // :346-348
pub fn decrypt(api_key: &str, encrypted_data: &str) -> CryptoResult<String> // :423-427
pub type CryptoResult<T> = Result<T, CryptoError>;                       // :150
```

**Encrypt** (`src/encryption.rs:290-338`): salt → `derive_key(salt, version)` →
`Aes256Gcm::new_from_slice` → random nonce → `encrypt` → `key.zeroize()` →
`magic‖version‖salt‖nonce‖ciphertext` base64. Identical plaintexts produce
different ciphertexts (fresh nonce each time; a fresh salt for a
single-payload call).

`encrypt_with_salt` takes the salt from the caller so that a **batch shares
one salt**: the Argon2id derivation is then performed once for the batch
instead of once per snippet (the derived-key cache hits for every payload
after the first). Every payload still gets its own random nonce, so the
ciphertexts stay independent under the shared key.

**Decrypt** (`src/encryption.rs:462-493`): base64 split → `derive_key(salt, version)` → nonce
length check (`InvalidData("Invalid nonce length")`) → `decrypt` (GCM tag
verified) → `drop(std::mem::take(&mut key))` → UTF-8 conversion. Any
tampering of salt (wrong key), nonce, or ciphertext fails; truncated or
non-base64 input fails as `InvalidData`.

## What Sync Actually Encrypts

| Path | Behaviour |
|------|-----------|
| Upload | `encrypt_snippets` (`src/sync.rs:1586-1600`) encrypts each local snippet with **one shared batch salt** (`encrypt_snippet_with_salt`, `src/sync.rs:1532-1545`), so the Argon2id derivation happens once per batch; records that fail encryption are collected into `failed_ids` (`src/sync.rs:1605-1626`) and surface as `skipped_count`. |
| Upload shape | `encrypt_snippet` (`src/sync.rs:1523-1530`) returns a `ProtoSnippet` with `description = ""`, `tags = []`, `command = <base64 ciphertext>`, and `encrypted = true`. |
| Download | `decrypt_snippet` (`src/sync.rs:1634-1662`) returns the snippet unchanged when `encrypted == false` (plaintext records are passed through as-is), otherwise decrypts `command`, JSON-parses it back into `EncryptedSnippetData`, and restores `description`, `command`, and `tags`. |
| Download failures | A decryption failure increments the page's decrypt-failure counter and the snippet's id is appended to the skipped-id list (`src/sync.rs:926-935`). |

The server enforces a **1 MiB cap on encrypted payloads**
(`DEFAULT_MAX_ENCRYPTED_PAYLOAD_LENGTH`, `snip-sync/src/lib.rs:114`, enforced at
`snip-sync/src/lib.rs:1035-1040`) so a single record can always be transported. Records above the
cap are refused, and the refusal is reported to the client in `skipped_ids`.

## Key Cache

```rust
static KEY_CACHE: LazyLock<Mutex<HashMap<(String, String, u8), DerivedKey>>> // src/encryption.rs:85-86
pub fn clear_key_cache()                                                // src/encryption.rs:117-122
pub(crate) fn key_cache_guard() -> KeyCacheGuard                         // src/encryption.rs:112-114
```

Session-local only: it avoids re-running Argon2id for the same
`(api_key, salt, version)` triple within one sync. Sharing one salt across a
batch is what makes the cache effective: with a per-snippet salt every payload
had its own cache entry and every snippet paid a full Argon2id derivation. `KeyCacheGuard` is an RAII guard whose
`Drop` clears the whole cache (`src/encryption.rs:106-110`); it is taken at the
top of `sync_encrypted_inner` (`src/sync.rs:553-561`) and of
`run_sync_with_limits` (`src/sync_commands.rs:831-839`), so the cache never
outlives the sync operation.

Poison recovery keeps the surviving entries (still valid derived keys) instead
of disabling the cache (`lock_key_cache`, `src/encryption.rs:94-102`). The cap
is `MAX_KEY_CACHE_SIZE = 10_000` (`src/encryption.rs:65`); on overflow half
the entries are evicted. Evicted and cleared values are `DerivedKey`, so
eviction wipes the key material.

## Error Types — `src/encryption.rs:139-150`

```rust
pub enum CryptoError {
    EncryptionFailed(String),
    DecryptionFailed(String),
    KeyDerivationFailed(String),
    InvalidData(String),
}
```

Blanket `From<CryptoError> for SnipError` (`src/error.rs:351-366`):
`EncryptionFailed` → `SyncFailureKind::EncryptionFailed`; `DecryptionFailed`,
`KeyDerivationFailed`, and `InvalidData` all → `SyncFailureKind::DecryptionFailed`.
Both target kinds classify as `FailureClass::Internal`, so the retry policy is
preserved (see [sync.md](sync.md#failure-classification)). `Display` never
includes key material.

## Failure Flow vs `last_sync`

Decryption/encryption failures do **not** advance the sync cursor.
`src/sync_commands.rs:1091` computes `has_failures = response.skipped_count > 0`,
and `last_sync` is only written when `!has_failures`
(`src/sync_commands.rs:1104`, `src/sync_commands.rs:1136`, `src/sync_commands.rs:1244`). A skipped record
counts as `failed`, never as a conflict, and the per-library result is `false`
(`src/sync_commands.rs:1113-1123`, `src/sync_commands.rs:1159-1176`, `src/sync_commands.rs:1269-1282`), so the run exits
non-zero and the records are retried on the next sync. No local data is rolled
back — a sync failure never undoes a committed local mutation.

## Test Coverage — `src/encryption.rs:522-848`

Round-trip, distinct-ciphertext per encryption, wrong-key failure, empty /
Unicode / 10 KB payloads, invalid base64, truncated payload, tampered
ciphertext/nonce/salt detection, constant-time helper (`ct_eq`,
`src/encryption.rs:157-159`), and cache-key uniqueness (same key → same hash,
different keys → different hashes).

## Key Files

- `src/encryption.rs` — params, payload, `derive_key`, `encrypt`/`decrypt`,
  `KEY_CACHE`, `CryptoError`, unit tests.
- `src/sync.rs:1523`, `:1634` — `encrypt_snippet` / `decrypt_snippet`, the
  client-side crypto seam.
- `src/sync_commands.rs:1091-1124` — the `skipped_count` gate on `last_sync`.
- `src/config/sync_settings.rs:236-334` — keychain-backed API-key storage.
- `src/error.rs:351-366` — `CryptoError → SyncFailureKind` mapping.

## Invariants and Gotchas

- **Argon2 parameter changes break all existing encrypted payloads** — version
  the format first; never silently retune memory/time/parallelism.
- **The API key does leave the client.** It travels as a `Bearer <api_key>`
  gRPC metadata header on every request (`src/sync.rs:332-350`), so the server
  can re-derive the payload key; the confidentiality this module provides is
  transport + at-rest, not server-blindness (see the trust-boundary note in the
  Overview). Errors and logs must never contain key material.
  `SyncSettings::drop` zeroizes the key and `Debug` prints `[REDACTED]`
  (`src/config/sync_settings.rs:134-169`). The header value is built in a
  `Zeroizing` buffer, and a header that cannot be encoded is **logged**, never
  dropped silently.
- **The cipher and the recovered plaintext are wiped.** `aes-gcm` is built with
  its `zeroize` feature, so the cipher's key schedule is wiped when it goes
  out of scope, and the decrypted plaintext buffer is wrapped in `Zeroizing` —
  including on the UTF-8 error path, where it used to be dropped unwiped.
- **No AAD binds the ciphertext to context** (accepted for current use);
  integrity comes from the GCM tag over ciphertext+nonce.
- **Nonce birthday bound** ~2⁴⁸ encryptions with random 12-byte nonces —
  fine for per-snippet sync payloads.
- **Metadata is not confidential.** `id`, `created_at`, `updated_at`,
  `device_id`, and `deleted` travel in plaintext; the server needs them.
- **Layer rule**: `encryption.rs` is sync-client; core (`library`, `sort`,
  `selector`) must not import it (`tests/architecture.rs`).
- **`decrypt_snippet` passes plaintext records through unchanged.** A record
  with `encrypted == false` is returned as-is, so mixing plaintext and
  encrypted records in one library is tolerated but means some content is
  never encrypted.
- **An encryption or decryption failure is a *skip*, not a conflict.** It
  increments `failed`, blocks the `last_sync` advance, and is retried on the
  next sync — see [sync.md](sync.md#the-skipped_count-rule).
