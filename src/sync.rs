//! **Layer: Sync-Client**
//!
//! gRPC sync client for communicating with snip-sync server.
//!
//! Handles bidirectional synchronization of snippets with encryption in transit.
//! Uses TLS for secure communication and AES-256-GCM for snippet encryption.
//!
//! # Sync Flow
//!
//! 1. Connect to server with TLS
//! 2. Encrypt local snippets with user's API key
//! 3. Send encrypted snippets with last sync timestamp
//! 4. Receive encrypted remote snippets
//! 5. Decrypt and merge with local storage

use crate::config::SyncSettings;
use crate::encryption;
use crate::error::{SnipError, SnipResult, SyncFailureKind};
use prost::Message;
use snip_proto::PremadeLibrary;
use snip_proto::snippet_sync_client::SnippetSyncClient;
use snip_proto::{
    CreateLibraryRequest, GetPremadeLibraryRequest, HealthRequest, Library, ListLibrariesRequest,
    ListPremadeLibrariesRequest, PushSnippetsRequest, RegisterRequest,
    SearchPremadeLibrariesRequest, SyncRequest,
};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tonic::Code;

/// Test-only: seal a version-2 payload bound to a snippet id.
///
/// Re-exported so integration tests can build a mixed-version library without
/// a production writer for version 2. Compiled out unless `test-support` is
/// enabled, and never part of the supported API.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use crate::encryption::seal_v2_for_test;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint, Uri};
use zeroize::Zeroizing;

static JITTER_COUNTER: AtomicU32 = AtomicU32::new(0);

const DEFAULT_MAX_RETRIES: u32 = 3; // Total attempts: 1 initial + 3 retries = 4
const DEFAULT_INITIAL_DELAY_MS: u64 = 100; // Initial backoff before first retry
const DEFAULT_MAX_DELAY_MS: u64 = 5000; // Cap exponential backoff at 5 seconds
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Conservative client-side byte ceiling for sync requests.
///
/// The server defaults to a 4 MiB gRPC message limit. This ceiling leaves
/// headroom for gRPC framing and transport overhead while keeping a safe
/// margin below the server default.
pub(crate) const DEFAULT_CLIENT_REQUEST_CEILING: usize = 3_584 * 1024; // 3.5 MiB

/// Hard bound on paginated fetches.
///
/// A buggy or malicious server answering `has_more = true` with non-empty
/// pages forever must not spin manual sync indefinitely. 10_000 pages is
/// far beyond any real library at any supported page size.
const MAX_PAGINATION_PAGES: usize = 10_000;

/// Client-side caps for premade-library endpoints (single-RPC, unbounded
/// by the protocol). Tonic's transport message limit is the only other
/// backstop, so reject absurd payloads with a clear error instead of
/// growing `Vec`/`String` allocations without bound.
const MAX_PREMADE_LIBRARIES: usize = 10_000;
const MAX_PREMADE_CONTENT_BYTES: usize = 4 * 1024 * 1024; // 4 MiB (server gRPC default)

/// Bounds network and retry work for one automatic-sync invocation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SyncRunLimits {
    pub deadline: std::time::Instant,
    pub request_timeout: Duration,
}

impl SyncRunLimits {
    pub(crate) fn remaining(self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(std::time::Instant::now())
    }
}

/// Check the remaining budget of a bounded (automatic) sync run.
///
/// `limits = None` is an unbounded manual sync and never fails this check.
/// An expired or exhausted deadline yields the typed timeout failure, which
/// classifies as [`crate::sync_failure::FailureClass::Transient`].
fn ensure_budget_for(limits: Option<SyncRunLimits>, context: &str) -> SnipResult<()> {
    if limits.is_some_and(|limits| limits.remaining().is_none_or(|duration| duration.is_zero())) {
        return Err(SnipError::sync_failure(
            SyncFailureKind::Timeout,
            Some(context),
        ));
    }
    Ok(())
}

/// Configuration for gRPC retry behavior with exponential backoff.
#[derive(Debug, Clone)]
pub struct SyncRetryConfig {
    pub max_retries: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for SyncRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            initial_delay_ms: DEFAULT_INITIAL_DELAY_MS,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
        }
    }
}

impl SyncRetryConfig {
    /// Returns `true` if the gRPC error status code is retryable.
    ///
    /// `OutOfRange` is deliberately excluded: tonic raises it when a message
    /// cannot be encoded or decoded within the configured size limit, which is
    /// a deterministic verdict about the payload rather than a transient
    /// condition. Retrying only burns the whole backoff ladder before
    /// surfacing an error the caller cannot act on differently.
    ///
    /// `ResourceExhausted` stays retryable on purpose — the server uses it for
    /// rate limiting (`Status::resource_exhausted("Rate limit exceeded")`), and
    /// `RetryBackoff::RateLimitAware` gives it a dedicated backoff.
    pub fn is_retryable_grpc_error(status: &tonic::Status) -> bool {
        !matches!(
            status.code(),
            Code::InvalidArgument
                | Code::NotFound
                | Code::AlreadyExists
                | Code::PermissionDenied
                | Code::Unauthenticated
                | Code::OutOfRange
        )
    }
}

fn default_retry_config() -> SyncRetryConfig {
    SyncRetryConfig::default()
}

fn retry_jitter_multiplier() -> f64 {
    let counter = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let combined = nanos.wrapping_add(counter.wrapping_mul(31));
    0.5 + ((combined as u64 % 1000) as f64 / 1000.0)
}

/// Backoff progression for the unified retry executor.
///
/// `Standard` reproduces the historical `retry_grpc!` / `retry_grpc_limited!`
/// progression (`initial_delay_ms * 2`, capped at `max_delay_ms`).
/// `RateLimitAware` preserves the `Sync`-RPC-only special case: a
/// `ResourceExhausted` failure backs off 4x up to 120s, all other failures
/// use the standard progression. Only `sync_with_retry` uses the aware
/// variant; every other RPC uses `Standard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryBackoff {
    Standard,
    RateLimitAware,
}

impl RetryBackoff {
    fn next_delay_ms(
        self,
        current_delay_ms: u64,
        status: &tonic::Status,
        config: &SyncRetryConfig,
    ) -> u64 {
        match self {
            Self::Standard => current_delay_ms.saturating_mul(2).min(config.max_delay_ms),
            Self::RateLimitAware => {
                if status.code() == Code::ResourceExhausted {
                    ((current_delay_ms as f64 * 4.0) as u64).min(120_000)
                } else {
                    current_delay_ms.saturating_mul(2).min(config.max_delay_ms)
                }
            }
        }
    }
}

/// Single retry/backoff policy for all gRPC operations.
///
/// This macro is the sole implementation of retry/backoff/deadline control
/// flow, replacing the former `retry_grpc!` / `retry_grpc_limited!` pair and
/// the manual `push_snippets_batch` / `sync_with_retry` loops. A macro (not a
/// generic async helper) is used because Tonic clients borrow `&mut self` per
/// RPC; a closure-based helper would require complex lifetime machinery for
/// no policy benefit.
///
/// Preserved semantics:
/// - total attempts = 1 initial + `max_retries` retries (default 4);
/// - retryable codes = all except `InvalidArgument`, `NotFound`,
///   `AlreadyExists`, `PermissionDenied`, `Unauthenticated`
///   (`SyncRetryConfig::is_retryable_grpc_error`);
/// - exponential backoff from `initial_delay_ms` with jitter in [0.5, 1.5),
///   progression via `RetryBackoff` (`Standard` everywhere except the
///   `Sync` RPC, which uses `RateLimitAware` for `ResourceExhausted`);
/// - `$limits = None` (manual sync, register, premade) runs unbounded except
///   for the transport request timeout;
/// - `$limits = Some` (automatic sync) bounds each RPC with
///   `tokio::time::timeout(remaining)` and refuses backoff sleeps that would
///   overrun the deadline, mapping all deadline expirations to
///   `SyncFailureKind::Timeout`;
/// - terminal transport errors map via `grpc_error_to_snip_error`.
///
/// Each call site still shows its operation name and request construction;
/// only the retry/backoff/deadline control flow is shared.
macro_rules! retry_grpc_unified {
    ($limits:expr, $op:expr, $name:expr, $backoff:expr) => {{
        let config = default_retry_config();
        let backoff_policy: RetryBackoff = $backoff;
        let mut delay_ms = config.initial_delay_ms;
        let mut attempt = 0u32;
        loop {
            let response = match $limits.and_then(SyncRunLimits::remaining) {
                Some(remaining) if !remaining.is_zero() => {
                    match tokio::time::timeout(remaining, $op).await {
                        Ok(response) => response,
                        Err(_) => {
                            break Err(SnipError::sync_failure(
                                crate::error::SyncFailureKind::Timeout,
                                Some("automatic sync deadline expired"),
                            ));
                        }
                    }
                }
                None if $limits.is_none() => $op.await,
                _ => {
                    break Err(SnipError::sync_failure(
                        crate::error::SyncFailureKind::Timeout,
                        Some("automatic sync deadline expired"),
                    ));
                }
            };
            match response {
                Ok(val) => break Ok(val),
                Err(e) => {
                    if !SyncRetryConfig::is_retryable_grpc_error(&e)
                        || attempt >= config.max_retries
                    {
                        break Err(grpc_error_to_snip_error($name, &e));
                    }
                    let actual_delay = (delay_ms as f64 * retry_jitter_multiplier()) as u64;
                    let delay = Duration::from_millis(actual_delay);
                    tracing::warn!(
                        "{} failed (attempt {}/{}): {}. Retrying in {}ms...",
                        $name,
                        attempt + 1,
                        config.max_retries + 1,
                        e,
                        actual_delay
                    );
                    if $limits.is_some_and(|limits| {
                        limits
                            .remaining()
                            .is_none_or(|remaining| remaining <= delay)
                    }) {
                        break Err(SnipError::sync_failure(
                            crate::error::SyncFailureKind::Timeout,
                            Some("automatic sync deadline expired during retry backoff"),
                        ));
                    }
                    tokio::time::sleep(delay).await;
                    delay_ms = backoff_policy.next_delay_ms(delay_ms, &e, &config);
                    attempt += 1;
                }
            }
        }
    }};
}

/// Convert a gRPC error status into a typed `SnipError`.
///
/// Distinguishes `NotFound` (library not found), `DeadlineExceeded` (timeout),
/// `InvalidArgument` (clock skew), `AlreadyExists` (the server already has a
/// library with this name) and `PermissionDenied` (the credential was
/// refused) from other non-retryable errors, so the failure classification
/// never depends on substring-matching an English gRPC status string.
fn grpc_error_to_snip_error(operation: &str, status: &tonic::Status) -> SnipError {
    if status.code() == Code::NotFound {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::LibraryNotFound,
            Some(&status.to_string()),
        )
    } else if status.code() == Code::DeadlineExceeded {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::Timeout,
            Some(&status.to_string()),
        )
    } else if status.code() == Code::AlreadyExists {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::CreateLibraryConflict,
            Some(&status.to_string()),
        )
    } else if status.code() == Code::PermissionDenied {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::AuthenticationFailed,
            Some(&status.to_string()),
        )
    } else if status.code() == Code::InvalidArgument {
        let msg = status.message();
        if msg.starts_with("CLOCK_SKEW:") {
            SnipError::sync_failure(crate::error::SyncFailureKind::ClockSkew, Some(msg))
        } else {
            SnipError::runtime_error(operation, Some(msg))
        }
    } else {
        SnipError::runtime_error(operation, Some(&status.to_string()))
    }
}

/// Add the API key as gRPC `authorization` metadata to a request.
///
/// Callers must have gone through [`SyncClient::require_api_key`] first. If an
/// empty key still reaches here the header is omitted and the request goes out
/// unauthenticated, which the server rejects with a bare 401 — loud enough in
/// the logs to diagnose, and never a panic.
///
/// A key that cannot be encoded as gRPC metadata is logged as an error too:
/// dropping the header silently would make the server report an invalid
/// credential for a credential that was never transmitted.
pub(crate) fn add_api_key_metadata<T>(request: &mut tonic::Request<T>, api_key: &str) {
    if api_key.is_empty() {
        tracing::error!("refusing to attach an empty API key to a sync request");
        return;
    }
    let header_value = zeroize::Zeroizing::new(format!("Bearer {api_key}"));
    match header_value.parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>() {
        Ok(val) => {
            request.metadata_mut().insert("authorization", val);
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                "failed to encode the API key as gRPC metadata; \
                 the request will be sent without an authorization header"
            );
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EncryptedSnippetData {
    description: String,
    command: String,
    tags: Vec<String>,
}

/// gRPC path of the `Sync` RPC (mirrors the generated client).
const SYNC_RPC_PATH: &str = "/snip_proto.SnippetSync/Sync";

/// gRPC codec that encodes a *shared* `SyncRequest`.
///
/// `tonic::Request::from_shared` does not exist in tonic 0.14 and the
/// generated client consumes an owned message, so the retry loop used to
/// deep-clone the whole request — up to 3.5 MiB of ciphertext — on every
/// attempt. This codec encodes an `Arc<SyncRequest>` by reference instead:
/// the message is built once and every attempt shares it.
///
/// The bytes on the wire are identical to `tonic_prost::ProstCodec`'s
/// output: prost encodes the same message value to the same bytes, and the
/// gRPC framing is applied by tonic's request body either way.
struct SharedSyncRequestCodec;

struct SharedSyncRequestEncoder;

impl tonic::codec::Encoder for SharedSyncRequestEncoder {
    type Item = std::sync::Arc<SyncRequest>;
    type Error = tonic::Status;

    fn encode(
        &mut self,
        item: Self::Item,
        buf: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Self::Error> {
        // Same encoding call as `tonic_prost::ProstEncoder`, but on a shared
        // reference: no deep copy of the payload.
        item.as_ref()
            .encode(buf)
            .expect("Message only errors if not enough space");
        Ok(())
    }
}

struct SyncResponseDecoder;

impl tonic::codec::Decoder for SyncResponseDecoder {
    type Item = crate::proto::SyncResponse;
    type Error = tonic::Status;

    fn decode(
        &mut self,
        buf: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Self::Error> {
        crate::proto::SyncResponse::decode(buf)
            .map(Some)
            .map_err(|error| tonic::Status::internal(error.to_string()))
    }
}

impl tonic::codec::Codec for SharedSyncRequestCodec {
    type Encode = std::sync::Arc<SyncRequest>;
    type Decode = crate::proto::SyncResponse;
    type Encoder = SharedSyncRequestEncoder;
    type Decoder = SyncResponseDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        SharedSyncRequestEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        SyncResponseDecoder
    }
}

/// Client for syncing snippets with a remote server.
///
/// Wraps a gRPC client with encryption handling for secure sync operations.
pub struct SyncClient {
    client: SnippetSyncClient<Channel>,
    /// Raw gRPC handle used for the `Sync` RPC.
    ///
    /// The generated client consumes an owned request message, which forced a
    /// deep clone of the whole payload on every retry attempt. This handle
    /// encodes an `Arc<SyncRequest>` instead (see
    /// [`SharedSyncRequestCodec`]), so the request is built once and shared.
    sync_grpc: tonic::client::Grpc<Channel>,
    settings: SyncSettings,
    limits: Option<SyncRunLimits>,
}

impl SyncClient {
    fn ensure_budget(&self) -> SnipResult<()> {
        ensure_budget_for(
            self.limits,
            "automatic sync deadline expired before network operation",
        )
    }

    /// Creates a new sync client connected to the server specified in settings.
    pub async fn create(settings: SyncSettings) -> SnipResult<Self> {
        Self::create_with_limits(settings, None).await
    }

    pub(crate) async fn create_with_limits(
        settings: SyncSettings,
        limits: Option<SyncRunLimits>,
    ) -> SnipResult<Self> {
        let server_url = settings.server_url.clone();

        let channel = create_tls_channel(&server_url, limits.map(|l| l.request_timeout))
            .await
            .map_err(|e| {
                SnipError::sync_failure(
                    crate::error::SyncFailureKind::ConnectFailed,
                    Some(&e.to_string()),
                )
            })?;

        Ok(Self {
            client: SnippetSyncClient::new(channel.clone()),
            sync_grpc: tonic::client::Grpc::new(channel),
            settings,
            limits,
        })
    }

    /// Encrypts local snippets, sends them to the server in bounded batches,
    /// and decrypts the response.
    ///
    /// Snippets that fail encryption/decryption are counted as skipped.
    /// Handles server-side pagination by fetching all pages before returning.
    /// Uploads are batched to stay within the gRPC message size ceiling.
    ///
    /// # Upload strategy
    ///
    /// All upload batches are sent before any response page is requested.
    /// For zero batches: an empty-upload `Sync(offset=0)` fetches the
    /// authoritative first response page (pull-only path).
    /// For one batch: `Sync(batch, offset=0)` carries the upload and returns
    /// the first response page in one RPC. For two or more batches: each batch
    /// is sent via `PushSnippets` (upload only), then a final empty-upload
    /// `Sync(offset=0)` fetches the authoritative first response page.
    /// This ordering ensures that `has_more == false` on the first response
    /// cannot truncate uploads, and the final response describes server state
    /// after all successful uploads.
    pub async fn sync_encrypted(
        &mut self,
        local_snippets: Vec<crate::proto::Snippet>,
        last_sync: i64,
        library_id: &str,
    ) -> SnipResult<crate::proto::SyncResponse> {
        self.sync_encrypted_with_cursors(local_snippets, last_sync, 0, library_id)
            .await
    }

    /// Sync with both cursors.
    ///
    /// `last_sync` is the timestamp cursor and `last_sync_sequence` is the
    /// server's write-sequence cursor. Both are sent in every request: the
    /// server picks the sequence filter when the sequence cursor is non-zero
    /// and falls back to the timestamp filter otherwise, so a client that
    /// holds no sequence cursor keeps working against a server that does not
    /// serve one.
    pub async fn sync_encrypted_with_cursors(
        &mut self,
        local_snippets: Vec<crate::proto::Snippet>,
        last_sync: i64,
        last_sync_sequence: i64,
        library_id: &str,
    ) -> SnipResult<crate::proto::SyncResponse> {
        self.sync_encrypted_inner(
            local_snippets,
            last_sync,
            last_sync_sequence,
            library_id,
            DEFAULT_CLIENT_REQUEST_CEILING,
        )
        .await
    }

    /// Encrypt and sync with a custom byte ceiling (for testing).
    ///
    /// Delegates to the real `sync_encrypted` logic but uses the provided
    /// `byte_ceiling` instead of `DEFAULT_CLIENT_REQUEST_CEILING`. This
    /// allows integration tests to force multi-batch uploads with fewer
    /// snippets by setting a lower ceiling.
    pub async fn sync_encrypted_with_ceiling(
        &mut self,
        local_snippets: Vec<crate::proto::Snippet>,
        last_sync: i64,
        library_id: &str,
        byte_ceiling: usize,
    ) -> SnipResult<crate::proto::SyncResponse> {
        self.sync_encrypted_inner(local_snippets, last_sync, 0, library_id, byte_ceiling)
            .await
    }

    /// Unified sync implementation shared by `sync_encrypted` and
    /// `sync_encrypted_with_ceiling`. Handles zero, one, and multiple
    /// upload batches, including the pull-only path (zero local snippets
    /// or all encryption failures).
    async fn sync_encrypted_inner(
        &mut self,
        local_snippets: Vec<crate::proto::Snippet>,
        last_sync: i64,
        last_sync_sequence: i64,
        library_id: &str,
        byte_ceiling: usize,
    ) -> SnipResult<crate::proto::SyncResponse> {
        let _key_cache_guard = encryption::key_cache_guard();
        self.ensure_budget()?;
        // The encryption phase is synchronous and dominated by Argon2id
        // (~67 ms per snippet with the shipped parameters). Running it on the
        // runtime thread would block the only worker thread of the
        // auto-sync runtime (`new_current_thread`), so the batch runs on the
        // blocking pool instead. The failure types are unchanged: an
        // exhausted budget still yields the typed timeout failure.
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        let limits = self.limits;
        let (encrypted_snippets, encrypt_failed_ids) = tokio::task::spawn_blocking(move || {
            encrypt_snippets(api_key.as_str(), &local_snippets, limits)
        })
        .await
        .map_err(|error| {
            SnipError::sync_failure(
                SyncFailureKind::EncryptionFailed,
                Some(&format!("snippet encryption task failed: {error}")),
            )
        })??;

        self.sync_prepared_encrypted_inner(
            encrypted_snippets,
            encrypt_failed_ids,
            last_sync,
            last_sync_sequence,
            library_id,
            byte_ceiling,
        )
        .await
    }

    /// The single zero/one/many batch transport implementation. Owns the
    /// complete logic shared by `sync_encrypted`/`sync_encrypted_with_ceiling`
    /// (real encryption) and the test-only injected-encryption caller
    /// (`sync_encrypted_with_test_encrypt`). Accepts pre-encrypted
    /// snippets plus the IDs that already failed encryption so test
    /// injection can drive the same path.
    async fn sync_prepared_encrypted_inner(
        &mut self,
        encrypted_snippets: Vec<crate::proto::Snippet>,
        encrypt_failed_ids: Vec<String>,
        last_sync: i64,
        last_sync_sequence: i64,
        library_id: &str,
        byte_ceiling: usize,
    ) -> SnipResult<crate::proto::SyncResponse> {
        let api_key = Zeroizing::new(self.settings.api_key.clone());

        let encrypt_failed_count = encrypt_failed_ids.len();
        let mut all_skipped_ids = encrypt_failed_ids;

        let batches = build_upload_batches(
            encrypted_snippets,
            library_id,
            last_sync,
            last_sync_sequence,
            self.settings.sync_limit_value(),
            byte_ceiling,
        )?;

        let mut all_server_snippets = Vec::new();
        let mut server_decrypt_failed_count = 0usize;
        let mut push_rejected_count = 0usize;
        let mut offset = 0;
        let total_batches = batches.len();

        match total_batches {
            0 => {
                // Zero batches: pull-only path. Send an empty-upload
                // SyncRequest at offset zero to retrieve remote snippets.
                let request = SyncRequest {
                    api_key: String::new(),
                    local_snippets: Vec::new(),
                    last_sync_timestamp: last_sync,
                    last_sync_sequence,
                    library_id: library_id.to_string(),
                    limit: self.settings.sync_limit_value(),
                    offset: 0,
                };
                let response = self.sync_with_retry(request, &api_key).await?;
                let has_more = response.has_more;
                let snippets_len = response.snippets.len();
                let server_timestamp = response.server_timestamp;
                let server_sequence = response.server_sequence;
                let message = response.message.clone();
                let total_count = response.total_count;

                Self::accumulate_page(
                    &response,
                    &api_key,
                    &mut all_server_snippets,
                    &mut server_decrypt_failed_count,
                    &mut all_skipped_ids,
                );
                offset = i32::try_from(snippets_len).unwrap_or(i32::MAX);

                return self
                    .paginate_remaining(
                        last_sync,
                        last_sync_sequence,
                        library_id,
                        &api_key,
                        &mut offset,
                        &mut all_server_snippets,
                        &mut server_decrypt_failed_count,
                        &mut all_skipped_ids,
                        server_timestamp,
                        server_sequence,
                        message,
                        total_count,
                        has_more,
                        snippets_len,
                        encrypt_failed_count,
                        push_rejected_count,
                    )
                    .await;
            }
            1 => {
                // Single batch: send via Sync (efficient — carries upload
                // and returns the first response page in one RPC).
                let batch = &batches[0];
                let request = SyncRequest {
                    api_key: String::new(),
                    local_snippets: batch.clone(),
                    last_sync_timestamp: last_sync,
                    last_sync_sequence,
                    library_id: library_id.to_string(),
                    limit: self.settings.sync_limit_value(),
                    offset,
                };
                let response = self.sync_with_retry(request, &api_key).await?;
                let has_more = response.has_more;
                let snippets_len = response.snippets.len();
                let server_timestamp = response.server_timestamp;
                let server_sequence = response.server_sequence;
                let message = response.message.clone();
                let total_count = response.total_count;

                Self::accumulate_page(
                    &response,
                    &api_key,
                    &mut all_server_snippets,
                    &mut server_decrypt_failed_count,
                    &mut all_skipped_ids,
                );
                offset = offset.saturating_add(i32::try_from(snippets_len).unwrap_or(i32::MAX));

                return self
                    .paginate_remaining(
                        last_sync,
                        last_sync_sequence,
                        library_id,
                        &api_key,
                        &mut offset,
                        &mut all_server_snippets,
                        &mut server_decrypt_failed_count,
                        &mut all_skipped_ids,
                        server_timestamp,
                        server_sequence,
                        message,
                        total_count,
                        has_more,
                        snippets_len,
                        encrypt_failed_count,
                        push_rejected_count,
                    )
                    .await;
            }
            _ => {
                // Multi-batch: upload via PushSnippets (upload only, no
                // response page). Preserve the original typed error instead
                // of flattening to SyncRequestFailed.
                for (batch_idx, batch) in batches.iter().enumerate() {
                    match self.push_snippets_batch(batch, library_id).await {
                        Ok(rejected) => {
                            push_rejected_count = push_rejected_count.saturating_add(rejected)
                        }
                        Err(e) => return Err(add_batch_context(e, batch_idx + 1, total_batches)),
                    }
                }

                // All uploads complete. Request the authoritative first
                // response page via an empty-upload Sync at offset zero.
                let request = SyncRequest {
                    api_key: String::new(),
                    local_snippets: Vec::new(),
                    last_sync_timestamp: last_sync,
                    last_sync_sequence,
                    library_id: library_id.to_string(),
                    limit: self.settings.sync_limit_value(),
                    offset: 0,
                };
                let response = self.sync_with_retry(request, &api_key).await?;
                let has_more = response.has_more;
                let snippets_len = response.snippets.len();
                let server_timestamp = response.server_timestamp;
                let server_sequence = response.server_sequence;
                let message = response.message.clone();
                let total_count = response.total_count;

                Self::accumulate_page(
                    &response,
                    &api_key,
                    &mut all_server_snippets,
                    &mut server_decrypt_failed_count,
                    &mut all_skipped_ids,
                );
                offset = i32::try_from(snippets_len).unwrap_or(i32::MAX);

                return self
                    .paginate_remaining(
                        last_sync,
                        last_sync_sequence,
                        library_id,
                        &api_key,
                        &mut offset,
                        &mut all_server_snippets,
                        &mut server_decrypt_failed_count,
                        &mut all_skipped_ids,
                        server_timestamp,
                        server_sequence,
                        message,
                        total_count,
                        has_more,
                        snippets_len,
                        encrypt_failed_count,
                        push_rejected_count,
                    )
                    .await;
            }
        }
    }

    /// Paginate remaining response pages after the first response page has
    /// been accumulated. Stops when `has_more` is false or an empty page is
    /// returned. Consumes the accumulated vectors when building the final
    /// response.
    #[allow(clippy::too_many_arguments)]
    async fn paginate_remaining(
        &mut self,
        last_sync: i64,
        last_sync_sequence: i64,
        library_id: &str,
        api_key: &str,
        offset: &mut i32,
        all_server_snippets: &mut Vec<crate::proto::Snippet>,
        server_decrypt_failed_count: &mut usize,
        all_skipped_ids: &mut Vec<String>,
        mut server_timestamp: i64,
        mut server_sequence: i64,
        mut message: String,
        mut total_count: i32,
        first_has_more: bool,
        first_snippets_len: usize,
        encrypt_failed_count: usize,
        push_rejected_count: usize,
    ) -> SnipResult<crate::proto::SyncResponse> {
        if !first_has_more || first_snippets_len == 0 {
            let snippets = std::mem::take(all_server_snippets);
            let skipped = std::mem::take(all_skipped_ids);
            return Self::build_sync_response(
                snippets,
                skipped,
                encrypt_failed_count,
                *server_decrypt_failed_count,
                push_rejected_count,
                server_timestamp,
                server_sequence,
                message,
                total_count,
            );
        }

        // Hard bound: a buggy or malicious server answering `has_more = true`
        // with non-empty pages forever must not spin manual sync
        // indefinitely. 10_000 pages at the default page size of 1000
        // snippets is far beyond any real library.
        const MAX_SYNC_PAGES: usize = MAX_PAGINATION_PAGES;
        let mut pages_fetched = 0usize;

        loop {
            pages_fetched += 1;
            if pages_fetched > MAX_SYNC_PAGES {
                return Err(SnipError::sync_failure(
                    SyncFailureKind::SyncRequestFailed,
                    Some(&format!(
                        "server pagination did not terminate after {MAX_SYNC_PAGES} pages; \
                         aborting incremental fetch"
                    )),
                ));
            }
            let request = SyncRequest {
                api_key: String::new(),
                local_snippets: Vec::new(),
                last_sync_timestamp: last_sync,
                last_sync_sequence,
                library_id: library_id.to_string(),
                limit: self.settings.sync_limit_value(),
                offset: *offset,
            };

            let response = self.sync_with_retry(request, api_key).await?;
            let has_more = response.has_more;
            let snippets_len = response.snippets.len();
            server_timestamp = response.server_timestamp;
            server_sequence = response.server_sequence;
            message = response.message.clone();
            total_count = response.total_count;

            Self::accumulate_page(
                &response,
                api_key,
                all_server_snippets,
                server_decrypt_failed_count,
                all_skipped_ids,
            );

            if !has_more || snippets_len == 0 {
                let snippets = std::mem::take(all_server_snippets);
                let skipped = std::mem::take(all_skipped_ids);
                return Self::build_sync_response(
                    snippets,
                    skipped,
                    encrypt_failed_count,
                    *server_decrypt_failed_count,
                    push_rejected_count,
                    server_timestamp,
                    server_sequence,
                    message,
                    total_count,
                );
            }

            let next_offset =
                offset.saturating_add(i32::try_from(snippets_len).unwrap_or(i32::MAX));
            // Detect i32 saturation: a library larger than ~2.1B snippets
            // cannot be paginated through a 32-bit offset. Surface an
            // explicit error instead of looping with an offset stuck at
            // i32::MAX (which would otherwise terminate only via the
            // MAX_SYNC_PAGES bound, masking the real cause).
            if next_offset == i32::MAX {
                return Err(SnipError::sync_failure(
                    SyncFailureKind::RequestTooLarge,
                    Some("library exceeds i32::MAX snippets; pagination offset saturated"),
                ));
            }
            *offset = next_offset;
        }
    }

    /// Decrypt and accumulate server snippets from a single response page.
    fn accumulate_page(
        response: &crate::proto::SyncResponse,
        api_key: &str,
        all_server_snippets: &mut Vec<crate::proto::Snippet>,
        server_decrypt_failed_count: &mut usize,
        all_skipped_ids: &mut Vec<String>,
    ) {
        // The server reports records it refused to store (validation failure,
        // upsert failure, or an id already held under a different user or
        // library). Folding them in keeps `skipped_count` honest instead of
        // discarding a partial failure the server told us about.
        all_skipped_ids.extend(response.skipped_ids.iter().cloned());

        for s in &response.snippets {
            match decrypt_snippet(api_key, s) {
                Ok(ds) => all_server_snippets.push(ds),
                Err(e) => {
                    *server_decrypt_failed_count += 1;
                    all_skipped_ids.push(s.id.clone());
                    tracing::warn!("Failed to decrypt snippet {}: {}", s.id, e);
                }
            }
        }
    }

    /// Build the final aggregated SyncResponse from accumulated state.
    fn build_sync_response(
        all_server_snippets: Vec<crate::proto::Snippet>,
        all_skipped_ids: Vec<String>,
        encrypt_failed_count: usize,
        server_decrypt_failed_count: usize,
        push_rejected_count: usize,
        server_timestamp: i64,
        server_sequence: i64,
        message: String,
        total_count: i32,
    ) -> SnipResult<crate::proto::SyncResponse> {
        // `push_rejected_count` covers records the server refused individually during
        // a multi-batch upload; those arrive as a count with no ids, so they
        // contribute to `skipped_count` only.
        let total_skipped = all_skipped_ids.len().saturating_add(push_rejected_count);
        let all_skipped_local = encrypt_failed_count > 0 && all_server_snippets.is_empty();
        let all_skipped_server = server_decrypt_failed_count > 0 && all_server_snippets.is_empty();
        let overall_success = !(all_skipped_local || all_skipped_server);

        Ok(crate::proto::SyncResponse {
            success: overall_success,
            message,
            snippets: all_server_snippets,
            server_timestamp,
            server_sequence,
            skipped_count: i32::try_from(total_skipped).unwrap_or(i32::MAX),
            skipped_ids: all_skipped_ids,
            has_more: false,
            total_count,
        })
    }

    /// Ensure an API key is configured before building an authenticated
    /// request.
    ///
    /// `sync.toml` deserializes `api_key` with `#[serde(default)]`, so a
    /// headerless legacy config parses fine with an empty key. Checking here
    /// fails fast with the actionable registration hint, instead of burning
    /// the whole retry/backoff ladder on requests that can only ever come back
    /// `Unauthenticated`.
    fn require_api_key(&self) -> SnipResult<()> {
        if self.settings.api_key.is_empty() {
            return Err(SnipError::runtime_error(
                "Sync API key missing",
                Some("No API key is configured. Run 'snp register --force' to provision one."),
            ));
        }
        Ok(())
    }

    /// Upload a batch of encrypted snippets via the PushSnippets RPC.
    ///
    /// Returns the number of records the server rejected individually.
    /// `PushSnippetsResponse` carries counts but no per-record ids, so those
    /// refusals are folded into `skipped_count` only.
    async fn push_snippets_batch(
        &mut self,
        snippets: &[crate::proto::Snippet],
        library_id: &str,
    ) -> SnipResult<usize> {
        self.ensure_budget()?;
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        // Build the request inside the retry body from the borrowed slice:
        // a failed attempt consumes its owned message, so cloning the full
        // multi-MiB batch up front would pay one extra deep copy on the
        // success path (one `to_vec` + one `clone` instead of one `to_vec`).
        let library_id = library_id.to_string();
        let response = retry_grpc_unified!(
            self.limits,
            async {
                let request = PushSnippetsRequest {
                    api_key: String::new(),
                    library_id: library_id.clone(),
                    snippets: snippets.to_vec(),
                };
                let mut grpc_req = tonic::Request::new(request);
                add_api_key_metadata(&mut grpc_req, &api_key);
                self.client.push_snippets(grpc_req).await
            },
            "PushSnippets",
            RetryBackoff::Standard
        )?;
        let inner = response.into_inner();
        let rejected = usize::try_from(inner.rejected_count).unwrap_or(usize::MAX);
        if !inner.success && rejected == 0 {
            // `success` is `rejected == 0`, so this is a whole-request
            // failure: auth, unknown library, transport-level refusal. Let it
            // abort the run.
            return Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::SyncRequestFailed,
                Some(&inner.message),
            ));
        }
        // A non-zero `rejected_count` means individual records were refused
        // (validation failure, cross-scope id collision) while the rest of the
        // batch was stored. Returning `Err` for that turned one bad record into
        // a permanent whole-library failure that also blocked every remaining
        // batch. Report it as a per-record skip instead, matching how the
        // single-batch `Sync` transport already handles the same condition.
        Ok(rejected)
    }

    /// Send the `Sync` RPC with a shared request message.
    ///
    /// Mirrors the generated `SnippetSyncClient::sync` call — same path, same
    /// readiness check, same method extension — but encodes the shared
    /// `Arc<SyncRequest>` instead of an owned clone.
    async fn sync_rpc(
        &mut self,
        request: tonic::Request<std::sync::Arc<SyncRequest>>,
    ) -> Result<tonic::Response<crate::proto::SyncResponse>, tonic::Status> {
        self.sync_grpc
            .ready()
            .await
            .map_err(|error| tonic::Status::unknown(format!("Service was not ready: {error}")))?;
        let codec = SharedSyncRequestCodec;
        let path = tonic::codegen::http::uri::PathAndQuery::from_static(SYNC_RPC_PATH);
        let mut request = request;
        request
            .extensions_mut()
            .insert(tonic::GrpcMethod::new("snip_proto.SnippetSync", "Sync"));
        self.sync_grpc.unary(request, path, codec).await
    }

    /// Retry logic for sync requests via the unified executor.
    ///
    /// `api_key` is passed explicitly rather than read from `request.api_key` so
    /// callers can leave the body field empty (avoiding leaking the key over the
    /// wire in the request body) while still authenticating via `authorization`
    /// metadata.
    async fn sync_with_retry(
        &mut self,
        request: SyncRequest,
        api_key: &str,
    ) -> SnipResult<crate::proto::SyncResponse> {
        if api_key.is_empty() {
            return Err(SnipError::runtime_error(
                "Sync API key missing",
                Some("No API key is configured. Run 'snp register --force' to provision one."),
            ));
        }
        // The request message is built once and shared by every attempt: the
        // codec encodes the `Arc` by reference, so a retry no longer deep
        // clones up to 3.5 MiB of ciphertext.
        let request = std::sync::Arc::new(request);
        let response = retry_grpc_unified!(
            self.limits,
            async {
                let mut grpc_req = tonic::Request::new(std::sync::Arc::clone(&request));
                add_api_key_metadata(&mut grpc_req, api_key);
                self.sync_rpc(grpc_req).await
            },
            "Sync request",
            RetryBackoff::RateLimitAware
        )?;
        Ok(response.into_inner())
    }

    /// Checks server health and returns `true` if the server is reachable.
    pub async fn health_check(&mut self) -> SnipResult<bool> {
        self.ensure_budget()?;
        match retry_grpc_unified!(
            self.limits,
            self.client.health(tonic::Request::new(HealthRequest {})),
            "Health check",
            RetryBackoff::Standard
        ) {
            Ok(response) => Ok(response.into_inner().healthy),
            Err(e) => {
                tracing::debug!(error = %e, "Health check failed");
                if matches!(
                    e,
                    SnipError::SyncFailure {
                        kind: crate::error::SyncFailureKind::Timeout,
                        ..
                    }
                ) {
                    Err(e)
                } else {
                    Ok(false)
                }
            }
        }
    }

    /// Registers a new device with the server and returns the API key and device ID.
    pub async fn register(server_url: String) -> SnipResult<(String, String)> {
        let channel = create_tls_channel(&server_url, None).await.map_err(|e| {
            SnipError::sync_failure(
                crate::error::SyncFailureKind::ConnectFailed,
                Some(&e.to_string()),
            )
        })?;

        let mut client = SnippetSyncClient::new(channel);

        // `Register` is deliberately NOT retried. The server mints a fresh
        // account and a fresh API key on every call and discards the request
        // body, so there is no idempotency key to deduplicate on: a retry
        // after a lost response would leave a second, live, untracked
        // credential on the server. One attempt, one account.
        let response = client
            .register(tonic::Request::new(RegisterRequest {
                device_id: String::new(),
            }))
            .await
            .map_err(|e| grpc_error_to_snip_error("Register request", &e))?;

        let response = response.into_inner();
        if response.success {
            Ok((response.api_key, response.device_id))
        } else {
            Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::RegistrationFailed,
                Some(&response.message),
            ))
        }
    }

    /// Lists all libraries on the sync server.
    pub async fn list_libraries(&mut self) -> SnipResult<Vec<Library>> {
        self.ensure_budget()?;
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        let mut all_libraries = Vec::new();
        let mut offset = 0i32;
        const PAGE_LIMIT: i32 = 50;
        let mut pages_fetched = 0usize;
        loop {
            pages_fetched += 1;
            if pages_fetched > MAX_PAGINATION_PAGES {
                return Err(SnipError::sync_failure(
                    SyncFailureKind::SyncRequestFailed,
                    Some(&format!(
                        "server pagination did not terminate after {MAX_PAGINATION_PAGES} pages; \
                         aborting list-libraries fetch"
                    )),
                ));
            }
            let response = retry_grpc_unified!(
                self.limits,
                async {
                    let mut req = tonic::Request::new(ListLibrariesRequest {
                        api_key: String::new(),
                        limit: PAGE_LIMIT,
                        offset,
                    });
                    add_api_key_metadata(&mut req, &api_key);
                    self.client.list_libraries(req).await
                },
                "List libraries",
                RetryBackoff::Standard
            )?;
            let inner = response.into_inner();
            let count = i32::try_from(inner.libraries.len()).unwrap_or(i32::MAX);
            all_libraries.extend(inner.libraries);
            // Server signals end-of-stream with `!has_more` (preferred).
            // `count < PAGE_LIMIT` is a fallback when the server returns
            // fewer than the limit (which is the last page by construction).
            // The `count == 0 && has_more` guard is paranoia against a
            // buggy server that returns empty pages without setting
            // `has_more = false` — without it, we'd loop forever.
            if !inner.has_more || count < PAGE_LIMIT || count == 0 {
                break;
            }
            let next_offset = offset.saturating_add(count);
            // Detect i32 saturation: an absurd library count cannot be
            // paginated through a 32-bit offset. Surface an explicit error
            // instead of looping with an offset stuck at i32::MAX.
            if next_offset == i32::MAX {
                return Err(SnipError::sync_failure(
                    SyncFailureKind::RequestTooLarge,
                    Some("library list exceeds i32::MAX entries; pagination offset saturated"),
                ));
            }
            offset = next_offset;
        }
        Ok(all_libraries)
    }

    /// Creates a new library on the sync server.
    ///
    /// The RPC is not idempotent on the wire — the server mints a fresh
    /// library id on every call — but the server enforces
    /// `UNIQUE(user_id, name)`, so a retry after a lost response comes back
    /// as `ALREADY_EXISTS`. That conflict is resolved by adopting the
    /// existing server library instead of failing: otherwise the local
    /// library would never be linked and every later sync would repeat the
    /// same doomed call.
    pub async fn create_library(&mut self, name: &str) -> SnipResult<Library> {
        self.ensure_budget()?;
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        let name_str = name.to_string();
        let response = retry_grpc_unified!(
            self.limits,
            async {
                let mut req = tonic::Request::new(CreateLibraryRequest {
                    api_key: String::new(),
                    name: name_str.clone(),
                });
                add_api_key_metadata(&mut req, &api_key);
                self.client.create_library(req).await
            },
            "Create library",
            RetryBackoff::Standard
        );

        let response = match response {
            Ok(response) => response,
            Err(e) => {
                if !matches!(
                    &e,
                    SnipError::SyncFailure {
                        kind: crate::error::SyncFailureKind::CreateLibraryConflict,
                        ..
                    }
                ) {
                    return Err(e);
                }
                // The library already exists on the server: adopt it instead
                // of leaving the local library permanently unlinked.
                let existing = self.find_library_by_name(&name_str).await?;
                tracing::info!(
                    library = %name_str,
                    server_id = %existing.id,
                    "Library already exists on the server; adopting the existing library"
                );
                return Ok(existing);
            }
        };

        let response = response.into_inner();
        if response.success {
            Ok(Library {
                id: response.library_id,
                name: name_str,
                created_at: time::OffsetDateTime::now_utc().unix_timestamp(),
                snippet_count: 0,
            })
        } else {
            Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::CreateLibraryFailed,
                Some(&response.message),
            ))
        }
    }

    /// Find a server library by its (case-insensitive) name.
    ///
    /// Returns `CreateLibraryConflict` when no library carries that name.
    async fn find_library_by_name(&mut self, name: &str) -> SnipResult<Library> {
        let wanted = name.trim().to_lowercase();
        let libraries = self.list_libraries().await?;
        libraries
            .into_iter()
            .find(|lib| lib.name.trim().to_lowercase() == wanted)
            .ok_or_else(|| {
                SnipError::sync_failure(
                    crate::error::SyncFailureKind::CreateLibraryConflict,
                    Some(&format!(
                        "server reported that library '{name}' already exists, \
                         but no such library is visible to this account"
                    )),
                )
            })
    }

    /// Lists all premade libraries available on the server.
    pub async fn list_premade_libraries(&mut self) -> SnipResult<Vec<PremadeLibrary>> {
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        // Premade RPCs historically ignore the automatic-sync deadline and run
        // unbounded (manual-only path); preserve `None` limits here.
        let response = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                let mut req = tonic::Request::new(ListPremadeLibrariesRequest {
                    api_key: String::new(),
                });
                add_api_key_metadata(&mut req, &api_key);
                self.client.list_premade_libraries(req).await
            },
            "List premade libraries",
            RetryBackoff::Standard
        )?;
        let libraries = response.into_inner().libraries;
        if libraries.len() > MAX_PREMADE_LIBRARIES {
            return Err(SnipError::sync_failure(
                SyncFailureKind::SyncRequestFailed,
                Some(&format!(
                    "premade library list too large ({} entries, limit {MAX_PREMADE_LIBRARIES}); \
                     refusing to allocate unbounded response",
                    libraries.len()
                )),
            ));
        }
        Ok(libraries)
    }

    /// Downloads a premade library's content from the server.
    pub async fn get_premade_library(&mut self, filename: &str) -> SnipResult<String> {
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        let filename_str = filename.to_string();
        // Preserve historical unbounded behavior for premade RPCs.
        let response = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                let mut req = tonic::Request::new(GetPremadeLibraryRequest {
                    api_key: String::new(),
                    filename: filename_str.clone(),
                });
                add_api_key_metadata(&mut req, &api_key);
                self.client.get_premade_library(req).await
            },
            "Get premade library",
            RetryBackoff::Standard
        )?;

        let response = response.into_inner();
        if response.success {
            if response.content.len() > MAX_PREMADE_CONTENT_BYTES {
                return Err(SnipError::sync_failure(
                    SyncFailureKind::SyncRequestFailed,
                    Some(&format!(
                        "premade library content too large ({} bytes, limit \
                         {MAX_PREMADE_CONTENT_BYTES}); refusing to allocate unbounded response",
                        response.content.len()
                    )),
                ));
            }
            Ok(response.content)
        } else {
            Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::GetPremadeLibraryFailed,
                Some(&response.message),
            ))
        }
    }

    /// Searches premade libraries on the server by query string.
    pub async fn search_premade_libraries(
        &mut self,
        query: &str,
    ) -> SnipResult<Vec<PremadeLibrary>> {
        self.require_api_key()?;
        let api_key = Zeroizing::new(self.settings.api_key.clone());
        let query_str = query.to_string();
        // Preserve historical unbounded behavior for premade RPCs.
        let response = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                let mut req = tonic::Request::new(SearchPremadeLibrariesRequest {
                    api_key: String::new(),
                    query: query_str.clone(),
                });
                add_api_key_metadata(&mut req, &api_key);
                self.client.search_premade_libraries(req).await
            },
            "Search premade libraries",
            RetryBackoff::Standard
        )?;
        let libraries = response.into_inner().libraries;
        if libraries.len() > MAX_PREMADE_LIBRARIES {
            return Err(SnipError::sync_failure(
                SyncFailureKind::SyncRequestFailed,
                Some(&format!(
                    "premade library search result too large ({} entries, limit \
                     {MAX_PREMADE_LIBRARIES}); refusing to allocate unbounded response",
                    libraries.len()
                )),
            ));
        }
        Ok(libraries)
    }
}

/// Returns `true` if plaintext HTTP should be allowed for the given URI.
///
/// Allows `http://` connections only when:
/// - the host is a loopback address (`localhost`, `127.0.0.1`, `[::1]`,
///   or any `127.x.x.x`), **or**
/// - the `SNIP_SYNC_ALLOW_HTTP` env var is set to a truthy value
///   (`true`/`1`/`yes`/`on`, case-insensitive).
fn allow_plaintext_http(uri: &Uri) -> bool {
    let scheme = uri.scheme_str().unwrap_or("https");
    if scheme != "http" {
        return true; // HTTPS or other schemes are fine.
    }
    let Some(host) = uri.host() else {
        return false;
    };
    if is_loopback(host) {
        return true;
    }
    // SNIP_SYNC_ALLOW_HTTP overrides the loopback check (for testing).
    matches!(
        std::env::var("SNIP_SYNC_ALLOW_HTTP").as_deref(),
        Ok(v) if matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
    )
}

/// Returns `true` if `host` resolves to a loopback address.
fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let stripped = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(addr) = stripped.parse::<std::net::IpAddr>() {
        if addr.is_loopback() {
            return true;
        }
        if let std::net::IpAddr::V6(v6) = addr
            && let Some(mapped) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4())
            && mapped.is_loopback()
        {
            return true;
        }
        return false;
    }
    false
}

async fn create_tls_channel(
    server_url: &str,
    request_timeout: Option<Duration>,
) -> Result<Channel, Box<dyn std::error::Error + Send + Sync>> {
    let uri: Uri = server_url.parse()?;
    let scheme = uri.scheme_str().unwrap_or("https").to_ascii_lowercase();
    let uri_host = uri.host().ok_or("No host in URI")?;

    if scheme == "http" && !allow_plaintext_http(&uri) {
        return Err(
            "Refusing plaintext gRPC to non-loopback host. Use https:// or set \
             SNIP_SYNC_ALLOW_HTTP=true for local development."
                .into(),
        );
    }

    let host = if scheme == "https" {
        Some(uri_host.to_string())
    } else {
        None
    };

    let connect_timeout_secs = std::env::var("SNP_SYNC_CONNECT_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    let configured_request_timeout = std::env::var("SNP_SYNC_REQUEST_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
    let request_timeout = request_timeout
        .unwrap_or_else(|| Duration::from_secs(configured_request_timeout))
        .min(Duration::from_secs(configured_request_timeout));

    let endpoint = Endpoint::new(uri)?
        .connect_timeout(Duration::from_secs(connect_timeout_secs))
        .timeout(request_timeout);

    let endpoint = if let Some(host) = host {
        let tls_config = ClientTlsConfig::new()
            .with_enabled_roots()
            .domain_name(host)
            // Skip ALPN h2 negotiation: assume the endpoint speaks HTTP/2
            // (gRPC). Servers without proper ALPN support still work; a
            // non-H2 endpoint surfaces as a confusing framing error.
            .assume_http2(true);
        endpoint.tls_config(tls_config)?
    } else {
        endpoint
    };

    let channel = endpoint.connect().await?;
    Ok(channel)
}

/// Encrypts a snippet's sensitive fields (description, command, tags) for sync.
pub fn encrypt_snippet(
    api_key: &str,
    snippet: &crate::proto::Snippet,
) -> SnipResult<crate::proto::Snippet> {
    encrypt_snippet_impl(snippet, |json| {
        encryption::encrypt(api_key, json).map_err(SnipError::from)
    })
}

/// Encrypts a snippet with a caller-provided salt.
///
/// Sharing one salt across a batch means the Argon2id derivation is done once
/// per batch instead of once per snippet; every payload still carries its own
/// random nonce.
fn encrypt_snippet_with_salt(
    api_key: &str,
    snippet: &crate::proto::Snippet,
    salt: &[u8; encryption::SALT_SIZE],
) -> SnipResult<crate::proto::Snippet> {
    encrypt_snippet_impl(snippet, |json| {
        encryption::encrypt_with_salt(api_key, json, salt).map_err(SnipError::from)
    })
}

fn encrypt_snippet_impl(
    snippet: &crate::proto::Snippet,
    encrypt: impl Fn(&str) -> SnipResult<String>,
) -> SnipResult<crate::proto::Snippet> {
    let data = EncryptedSnippetData {
        description: snippet.description.clone(),
        command: snippet.command.clone(),
        tags: snippet.tags.clone(),
    };

    let json = serde_json::to_string(&data).map_err(|e| {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::EncryptionFailed,
            Some(&e.to_string()),
        )
    })?;

    let encrypted = encrypt(&json)?;

    Ok(crate::proto::Snippet {
        id: snippet.id.clone(),
        description: String::new(),
        command: encrypted,
        tags: vec![],
        created_at: snippet.created_at,
        updated_at: snippet.updated_at,
        device_id: snippet.device_id.clone(),
        deleted: snippet.deleted,
        encrypted: true,
    })
}

/// Encrypt a batch of snippets, returning the successfully encrypted
/// snippets and the IDs that failed encryption.
///
/// The remaining budget is re-checked before every snippet: the encryption
/// phase is synchronous and dominated by Argon2id, so an over-budget batch
/// must fail fast with the typed timeout failure instead of running to
/// completion and only then timing out on the RPC.
fn encrypt_snippets(
    api_key: &str,
    snippets: &[crate::proto::Snippet],
    limits: Option<SyncRunLimits>,
) -> SnipResult<(Vec<crate::proto::Snippet>, Vec<String>)> {
    // One salt for the whole batch: the Argon2id derivation — the dominant
    // cost of the encryption phase — is then performed once for the batch
    // instead of once per snippet, because the derived-key cache is keyed on
    // (api key, salt). Each payload still gets its own random nonce, so the
    // ciphertexts stay independent under the shared key.
    let salt = encryption::generate_salt();
    encrypt_snippets_with(snippets, limits, |s| {
        encrypt_snippet_with_salt(api_key, s, &salt)
    })
}

/// Encrypt a batch of snippets using the provided encrypt function,
/// returning the successfully encrypted snippets and the IDs that
/// failed. Used by tests to inject encryption failures.
fn encrypt_snippets_with(
    snippets: &[crate::proto::Snippet],
    limits: Option<SyncRunLimits>,
    encrypt_fn: impl Fn(&crate::proto::Snippet) -> SnipResult<crate::proto::Snippet>,
) -> SnipResult<(Vec<crate::proto::Snippet>, Vec<String>)> {
    let mut encrypted = Vec::new();
    let mut failed_ids = Vec::new();
    for s in snippets {
        ensure_budget_for(
            limits,
            "automatic sync deadline expired during snippet encryption",
        )?;
        match encrypt_fn(s) {
            Ok(es) => encrypted.push(es),
            Err(e) => {
                failed_ids.push(s.id.clone());
                tracing::warn!("Failed to encrypt snippet {}: {}", s.id, e);
            }
        }
    }
    Ok((encrypted, failed_ids))
}

/// Decrypts a snippet's encrypted fields received from the sync server.
///
/// The snippet id is passed into the cipher because payload version 2
/// authenticates it as associated data: a ciphertext moved to a different row
/// fails the tag check instead of decrypting into the wrong snippet. Version 0
/// and 1 payloads ignore it.
pub fn decrypt_snippet(
    api_key: &str,
    snippet: &crate::proto::Snippet,
) -> SnipResult<crate::proto::Snippet> {
    if !snippet.encrypted {
        return Ok(snippet.clone());
    }

    let decrypted = encryption::decrypt_for_snippet(api_key, &snippet.command, &snippet.id)?;

    let data: EncryptedSnippetData = serde_json::from_str(&decrypted).map_err(|e| {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::DecryptionFailed,
            Some(&e.to_string()),
        )
    })?;

    Ok(crate::proto::Snippet {
        id: snippet.id.clone(),
        description: data.description,
        command: data.command,
        tags: data.tags,
        created_at: snippet.created_at,
        updated_at: snippet.updated_at,
        device_id: snippet.device_id.clone(),
        deleted: snippet.deleted,
        encrypted: false,
    })
}

/// Measure the encoded size of a `SyncRequest` carrying the given batch.
/// `SyncRequest` is the larger of the two request envelopes used during sync;
/// batches that fit `SyncRequest` also fit `PushSnippetsRequest`.
fn sync_request_encoded_len(
    batch: &[crate::proto::Snippet],
    library_id: &str,
    last_sync: i64,
    last_sync_sequence: i64,
    sync_limit: i32,
) -> usize {
    let request = SyncRequest {
        api_key: String::new(),
        local_snippets: batch.to_vec(),
        last_sync_timestamp: last_sync,
        last_sync_sequence,
        library_id: library_id.to_string(),
        limit: sync_limit,
        offset: 0,
    };
    request.encoded_len()
}

fn varint_encoded_len(mut value: usize) -> usize {
    let mut length = 1;
    while value >= 128 {
        value >>= 7;
        length += 1;
    }
    length
}

fn sync_request_base_encoded_len(
    library_id: &str,
    last_sync: i64,
    last_sync_sequence: i64,
    sync_limit: i32,
) -> usize {
    sync_request_encoded_len(&[], library_id, last_sync, last_sync_sequence, sync_limit)
}

fn snippet_field_encoded_len(snippet: &crate::proto::Snippet) -> usize {
    let encoded_len = snippet.encoded_len();
    // `local_snippets` is a repeated message field: one-byte field tag,
    // length varint, then the encoded message.
    1 + varint_encoded_len(encoded_len) + encoded_len
}

/// Hard bound on the number of snippets in one sync request.
///
/// The server rejects any request carrying more than `snip-sync`'s
/// `DEFAULT_MAX_SYNC_SNIPPETS` snippets, so the client has to split on this
/// dimension too: a byte ceiling alone lets a library of many small snippets
/// build a batch the server refuses.
pub(crate) const DEFAULT_MAX_SYNC_SNIPPETS_PER_REQUEST: usize = 10_000;

/// Build byte-bounded upload batches from encrypted snippets.
///
/// Uses Prost encoded length to measure the actual request size. Each batch is
/// measured against `SyncRequest` (the larger envelope used for the first
/// batch); batches that fit `SyncRequest` also fit `PushSnippetsRequest`. The
/// sequence cursor is part of every `SyncRequest`, so it is part of the
/// measured envelope: a non-zero cursor costs a few more bytes on the wire
/// and the ceiling must account for it.
///
/// Returns `RequestTooLarge` if any individual snippet exceeds the ceiling
/// before any batch is sent. Batches are built incrementally: tentatively
/// append one snippet, measure, keep or finalize. After an overflow split the
/// new singleton is immediately re-validated so an oversized item following a
/// small item is caught before any remote mutation.
pub(crate) fn build_upload_batches(
    encrypted_snippets: Vec<crate::proto::Snippet>,
    library_id: &str,
    last_sync: i64,
    last_sync_sequence: i64,
    sync_limit: i32,
    byte_ceiling: usize,
) -> SnipResult<Vec<Vec<crate::proto::Snippet>>> {
    build_upload_batches_with_limits(
        encrypted_snippets,
        library_id,
        last_sync,
        last_sync_sequence,
        sync_limit,
        byte_ceiling,
        DEFAULT_MAX_SYNC_SNIPPETS_PER_REQUEST,
    )
}

/// Build upload batches bounded by both a byte ceiling and a snippet count.
///
/// The server refuses a request whose snippet count exceeds
/// `DEFAULT_MAX_SYNC_SNIPPETS_PER_REQUEST`, so the count is a second,
/// independent limit: many small snippets fit inside the byte ceiling but
/// still overflow the server's per-request cap.
fn build_upload_batches_with_limits(
    mut encrypted_snippets: Vec<crate::proto::Snippet>,
    library_id: &str,
    last_sync: i64,
    last_sync_sequence: i64,
    sync_limit: i32,
    byte_ceiling: usize,
    count_ceiling: usize,
) -> SnipResult<Vec<Vec<crate::proto::Snippet>>> {
    // Sort by snippet ID for deterministic ordering across retries.
    encrypted_snippets.sort_by(|a, b| a.id.cmp(&b.id));

    let mut batches: Vec<Vec<crate::proto::Snippet>> = Vec::new();
    let mut current_batch: Vec<crate::proto::Snippet> = Vec::new();
    let base_encoded_size =
        sync_request_base_encoded_len(library_id, last_sync, last_sync_sequence, sync_limit);
    let mut current_encoded_size = base_encoded_size;

    for snippet in encrypted_snippets {
        let snippet_encoded_size = snippet_field_encoded_len(&snippet);
        current_batch.push(snippet);
        current_encoded_size += snippet_encoded_size;

        if current_encoded_size > byte_ceiling {
            if current_batch.len() == 1 {
                let oversized = &current_batch[0];
                return Err(SnipError::sync_failure(
                    SyncFailureKind::RequestTooLarge,
                    Some(&format!(
                        "snippet '{}' encoded size {} bytes exceeds request ceiling {} bytes; \
                         the local snippet is unchanged — raise both server and client message \
                         limits or reduce/split the snippet",
                        oversized.id, current_encoded_size, byte_ceiling,
                    )),
                ));
            }
            // Remove the overflow snippet and finalize the prior batch.
            // The batch just received a push, so it is logically non-empty;
            // handle the impossible empty case as a typed error, not a panic.
            let Some(overflow) = current_batch.pop() else {
                debug_assert!(
                    !current_batch.is_empty(),
                    "batch just pushed, must be non-empty"
                );
                return Err(SnipError::sync_failure(
                    SyncFailureKind::SyncRequestFailed,
                    Some("batch underflow while splitting upload batches"),
                ));
            };
            batches.push(current_batch);
            current_batch = vec![overflow];
            current_encoded_size = base_encoded_size + snippet_encoded_size;

            // Re-validate the new singleton immediately so an oversized
            // item following a small item is caught before any remote
            // mutation.
            let singleton_size = current_encoded_size;
            if singleton_size > byte_ceiling {
                let oversized = &current_batch[0];
                return Err(SnipError::sync_failure(
                    SyncFailureKind::RequestTooLarge,
                    Some(&format!(
                        "snippet '{}' encoded size {} bytes exceeds request ceiling {} bytes; \
                         the local snippet is unchanged — raise both server and client message \
                         limits or reduce/split the snippet",
                        oversized.id, singleton_size, byte_ceiling,
                    )),
                ));
            }
        }

        // Split on the snippet count as well: the byte ceiling alone would
        // let a library of many small snippets build a batch the server
        // refuses.
        if count_ceiling > 0 && current_batch.len() >= count_ceiling {
            batches.push(std::mem::take(&mut current_batch));
            current_encoded_size = base_encoded_size;
        }
    }

    if !current_batch.is_empty() {
        batches.push(current_batch);
    }

    Ok(batches)
}

/// Add batch context to a sync error while preserving its classification.
///
/// `SyncFailure` kinds (e.g. `ClockSkew`, `Timeout`) keep their kind; other
/// variants must NOT be re-wrapped as `SyncRequestFailed` — that would
/// classify persistent server-side faults (e.g. gRPC `internal`, which maps
/// to `Runtime` → `FailureClass::Internal`) as `Transient` and retry them
/// forever instead of escalating to attention-required.
fn add_batch_context(error: SnipError, batch: usize, total: usize) -> SnipError {
    let ctx = format!("batch {batch}/{total}");
    match error {
        SnipError::SyncFailure { kind, detail } => {
            let new_detail = match detail {
                Some(d) => format!("{ctx}: {d}"),
                None => ctx,
            };
            SnipError::SyncFailure {
                kind,
                detail: Some(new_detail),
            }
        }
        SnipError::Runtime { message, detail } => SnipError::Runtime {
            message: format!("{ctx}: {message}"),
            detail,
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl SyncClient {
        /// Test-only: drive the prepared transport with an injected
        /// encrypt function. Used by the all-encryption-failed regression
        /// to exercise the zero-batch pull path when every local snippet
        /// fails encryption. Compiled only for unit tests.
        async fn sync_encrypted_with_test_encrypt<F>(
            &mut self,
            local_snippets: Vec<crate::proto::Snippet>,
            last_sync: i64,
            library_id: &str,
            byte_ceiling: usize,
            encrypt_fn: F,
        ) -> SnipResult<crate::proto::SyncResponse>
        where
            F: Fn(&crate::proto::Snippet) -> SnipResult<crate::proto::Snippet>,
        {
            self.ensure_budget()?;
            let (encrypted_snippets, encrypt_failed_ids) =
                encrypt_snippets_with(&local_snippets, self.limits, encrypt_fn)?;
            self.sync_prepared_encrypted_inner(
                encrypted_snippets,
                encrypt_failed_ids,
                last_sync,
                0,
                library_id,
                byte_ceiling,
            )
            .await
        }
    }

    #[test]
    fn test_default_retry_config() {
        let config = SyncRetryConfig::default();
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.initial_delay_ms, 100);
        assert_eq!(config.max_delay_ms, 5000);
    }

    #[test]
    fn test_non_retryable_errors() {
        let non_retryable = [
            tonic::Status::invalid_argument("test"),
            tonic::Status::not_found("test"),
            tonic::Status::already_exists("test"),
            tonic::Status::permission_denied("test"),
            tonic::Status::unauthenticated("test"),
            // Deterministic encode/decode size failure — retrying cannot help.
            tonic::Status::out_of_range("message too large"),
        ];
        for status in &non_retryable {
            assert!(
                !SyncRetryConfig::is_retryable_grpc_error(status),
                "Expected {:?} to be non-retryable",
                status.code()
            );
        }

        let retryable = [
            tonic::Status::internal("test"),
            tonic::Status::unavailable("test"),
            tonic::Status::deadline_exceeded("test"),
            tonic::Status::resource_exhausted("rate limited"), // 429 - should be retryable
        ];
        for status in &retryable {
            assert!(
                SyncRetryConfig::is_retryable_grpc_error(status),
                "Expected {:?} to be retryable",
                status.code()
            );
        }
    }

    #[test]
    fn deadline_exceeded_is_a_typed_timeout() {
        let error = grpc_error_to_snip_error(
            "sync",
            &tonic::Status::deadline_exceeded("budget exhausted"),
        );
        assert!(matches!(
            error,
            SnipError::SyncFailure {
                kind: crate::error::SyncFailureKind::Timeout,
                ..
            }
        ));
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&error),
            crate::sync_failure::FailureClass::Transient
        );
    }

    #[test]
    fn retry_jitter_stays_within_documented_bounds() {
        for _ in 0..1000 {
            let m = retry_jitter_multiplier();
            assert!(
                (0.5..1.5).contains(&m),
                "jitter multiplier {m} outside [0.5, 1.5)"
            );
        }
    }

    #[test]
    fn retry_backoff_preserves_historical_progression() {
        let config = SyncRetryConfig::default();
        let unavailable = tonic::Status::unavailable("x");
        let rate_limited = tonic::Status::resource_exhausted("rate limited");

        // Standard: 2x, capped at 5s.
        assert_eq!(
            RetryBackoff::Standard.next_delay_ms(100, &unavailable, &config),
            200
        );
        assert_eq!(
            RetryBackoff::Standard.next_delay_ms(4000, &unavailable, &config),
            5000
        );
        assert_eq!(
            RetryBackoff::Standard.next_delay_ms(5000, &unavailable, &config),
            5000
        );
        // Standard ignores the rate-limit signal.
        assert_eq!(
            RetryBackoff::Standard.next_delay_ms(100, &rate_limited, &config),
            200
        );

        // RateLimitAware: 4x up to 120s for ResourceExhausted, else standard.
        assert_eq!(
            RetryBackoff::RateLimitAware.next_delay_ms(100, &rate_limited, &config),
            400
        );
        assert_eq!(
            RetryBackoff::RateLimitAware.next_delay_ms(30_000, &rate_limited, &config),
            120_000
        );
        assert_eq!(
            RetryBackoff::RateLimitAware.next_delay_ms(50_000, &rate_limited, &config),
            120_000
        );
        assert_eq!(
            RetryBackoff::RateLimitAware.next_delay_ms(100, &unavailable, &config),
            200
        );
    }

    #[tokio::test]
    async fn retry_non_retryable_gets_one_attempt() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                probe.fetch_add(1, Ordering::SeqCst);
                Err::<tonic::Response<()>, tonic::Status>(tonic::Status::invalid_argument(
                    "bad snippet id",
                ))
            },
            "test op",
            RetryBackoff::Standard
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(result.unwrap_err(), SnipError::Runtime { .. }));
    }

    #[tokio::test]
    async fn retry_retryable_reaches_configured_attempt_count() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                probe.fetch_add(1, Ordering::SeqCst);
                Err::<tonic::Response<()>, tonic::Status>(tonic::Status::unavailable("transient"))
            },
            "test op",
            RetryBackoff::Standard
        );
        // Default config: 1 initial + 3 retries = 4 attempts.
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        assert!(matches!(result.unwrap_err(), SnipError::Runtime { .. }));
    }

    #[tokio::test]
    async fn retry_eventual_success_stops_retries() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                let n = probe.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Err::<tonic::Response<()>, tonic::Status>(tonic::Status::unavailable(
                        "transient",
                    ))
                } else {
                    Ok(tonic::Response::new(()))
                }
            },
            "test op",
            RetryBackoff::Standard
        );
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_limited_refuses_backoff_when_deadline_short() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let limits = SyncRunLimits {
            deadline: std::time::Instant::now() + Duration::from_millis(10),
            request_timeout: Duration::from_secs(30),
        };
        // Default initial backoff is 100ms with 0.5-1.5x jitter (50-150ms),
        // which cannot fit in a 10ms budget, so the retry must be refused
        // without sleeping.
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            Some(limits),
            async {
                probe.fetch_add(1, Ordering::SeqCst);
                Err::<tonic::Response<()>, tonic::Status>(tonic::Status::unavailable("transient"))
            },
            "test op",
            RetryBackoff::Standard
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        match result.unwrap_err() {
            SnipError::SyncFailure { kind, detail } => {
                assert!(matches!(kind, crate::error::SyncFailureKind::Timeout));
                let detail = detail.expect("timeout detail");
                assert!(detail.contains("during retry backoff"), "{detail}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_limited_expired_before_request_maps_to_timeout() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let limits = SyncRunLimits {
            deadline: std::time::Instant::now(),
            request_timeout: Duration::from_secs(30),
        };
        // Give the deadline a moment to pass so `remaining()` is None or zero.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            Some(limits),
            async {
                probe.fetch_add(1, Ordering::SeqCst);
                Err::<tonic::Response<()>, tonic::Status>(tonic::Status::unavailable("transient"))
            },
            "test op",
            RetryBackoff::Standard
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        assert!(matches!(
            result.unwrap_err(),
            SnipError::SyncFailure {
                kind: crate::error::SyncFailureKind::Timeout,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn retry_limited_deadline_during_rpc_maps_to_timeout() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let attempts = Arc::new(AtomicU32::new(0));
        let probe = Arc::clone(&attempts);
        let limits = SyncRunLimits {
            deadline: std::time::Instant::now() + Duration::from_millis(20),
            request_timeout: Duration::from_secs(30),
        };
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            Some(limits),
            async {
                probe.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                Err::<tonic::Response<()>, tonic::Status>(tonic::Status::unavailable("transient"))
            },
            "test op",
            RetryBackoff::Standard
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            result.unwrap_err(),
            SnipError::SyncFailure {
                kind: crate::error::SyncFailureKind::Timeout,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn retry_unbounded_manual_path_has_no_deadline_wrapper() {
        let result: SnipResult<tonic::Response<()>> = retry_grpc_unified!(
            None::<SyncRunLimits>,
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok::<tonic::Response<()>, tonic::Status>(tonic::Response::new(()))
            },
            "test op",
            RetryBackoff::Standard
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_encrypt_decrypt_snippet_roundtrip() {
        let api_key = "test-api-key-for-encryption";
        let snippet = crate::proto::Snippet {
            id: "test-id".to_string(),
            description: "Test Description".to_string(),
            command: "echo hello world".to_string(),
            tags: vec!["bash".to_string(), "test".to_string()],
            created_at: 1000,
            updated_at: 2000,
            device_id: "device-1".to_string(),
            deleted: false,
            encrypted: false,
        };

        let encrypted = encrypt_snippet(api_key, &snippet).unwrap();
        assert!(encrypted.encrypted);
        assert_eq!(encrypted.id, "test-id");
        assert_eq!(encrypted.description, "");
        assert!(encrypted.tags.is_empty());
        assert!(!encrypted.command.is_empty());
        assert_ne!(encrypted.command, "echo hello world");

        let decrypted = decrypt_snippet(api_key, &encrypted).unwrap();
        assert!(!decrypted.encrypted);
        assert_eq!(decrypted.description, "Test Description");
        assert_eq!(decrypted.command, "echo hello world");
        assert_eq!(decrypted.tags, vec!["bash", "test"]);
        assert_eq!(decrypted.created_at, 1000);
        assert_eq!(decrypted.updated_at, 2000);
        assert_eq!(decrypted.device_id, "device-1");
    }

    #[test]
    fn test_decrypt_non_encrypted_passthrough() {
        let api_key = "test-api-key";
        let snippet = crate::proto::Snippet {
            id: "test-id".to_string(),
            description: "desc".to_string(),
            command: "cmd".to_string(),
            tags: vec![],
            created_at: 0,
            updated_at: 0,
            device_id: "device".to_string(),
            deleted: false,
            encrypted: false,
        };

        let result = decrypt_snippet(api_key, &snippet).unwrap();
        assert_eq!(result.description, "desc");
        assert_eq!(result.command, "cmd");
    }

    #[test]
    fn test_decrypt_wrong_key_fails() {
        let snippet = crate::proto::Snippet {
            id: "test-id".to_string(),
            description: "desc".to_string(),
            command: "cmd".to_string(),
            tags: vec![],
            created_at: 0,
            updated_at: 0,
            device_id: "device".to_string(),
            deleted: false,
            encrypted: false,
        };

        let encrypted = encrypt_snippet("correct-key", &snippet).unwrap();
        let result = decrypt_snippet("wrong-key", &encrypted);
        assert!(result.is_err());
    }

    #[test]
    fn test_encrypt_decrypt_with_special_characters() {
        let api_key = "test-key-special-chars";
        let snippet = crate::proto::Snippet {
            id: "id".to_string(),
            description: "Unicode: 你好世界 🌍".to_string(),
            command: "echo 'hello \"world\"' && echo $HOME".to_string(),
            tags: vec!["tag with spaces".to_string()],
            created_at: 0,
            updated_at: 0,
            device_id: "device".to_string(),
            deleted: false,
            encrypted: false,
        };

        let encrypted = encrypt_snippet(api_key, &snippet).unwrap();
        let decrypted = decrypt_snippet(api_key, &encrypted).unwrap();
        assert_eq!(decrypted.description, "Unicode: 你好世界 🌍");
        assert_eq!(decrypted.command, "echo 'hello \"world\"' && echo $HOME");
        assert_eq!(decrypted.tags, vec!["tag with spaces"]);
    }

    // ── Batching tests ─────────────────────────────────────────────

    fn make_encrypted_snippet(id: &str, command_size: usize) -> crate::proto::Snippet {
        crate::proto::Snippet {
            id: id.to_string(),
            description: String::new(),
            command: "x".repeat(command_size),
            tags: vec![],
            created_at: 1000,
            updated_at: 2000,
            device_id: "device-1".to_string(),
            deleted: false,
            encrypted: true,
        }
    }

    #[test]
    fn test_build_upload_batches_empty_list() {
        let batches = build_upload_batches(
            Vec::new(),
            "lib",
            0,
            0,
            1000,
            DEFAULT_CLIENT_REQUEST_CEILING,
        )
        .unwrap();
        assert!(batches.is_empty());
    }

    #[test]
    fn test_build_upload_batches_single_small_item() {
        let snippets = vec![make_encrypted_snippet("a", 100)];
        let batches =
            build_upload_batches(snippets, "lib", 0, 0, 1000, DEFAULT_CLIENT_REQUEST_CEILING)
                .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].id, "a");
    }

    #[test]
    fn test_build_upload_batches_fits_one_request() {
        let snippets: Vec<_> = (0..5)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 50))
            .collect();
        let batches =
            build_upload_batches(snippets, "lib", 0, 0, 1000, DEFAULT_CLIENT_REQUEST_CEILING)
                .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 5);
    }

    #[test]
    fn test_build_upload_batches_splits_on_the_snippet_count_ceiling() {
        let snippets: Vec<_> = (0..5)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 10))
            .collect();
        let batches = build_upload_batches_with_limits(
            snippets,
            "lib",
            0,
            0,
            1000,
            DEFAULT_CLIENT_REQUEST_CEILING,
            2,
        )
        .unwrap();
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[2].len(), 1);
    }

    #[test]
    fn test_build_upload_batches_never_exceeds_the_server_count_cap() {
        let snippets: Vec<_> = (0..DEFAULT_MAX_SYNC_SNIPPETS_PER_REQUEST + 1)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 10))
            .collect();
        let batches =
            build_upload_batches(snippets, "lib", 0, 0, 1000, DEFAULT_CLIENT_REQUEST_CEILING)
                .unwrap();
        assert_eq!(batches.len(), 2);
        for batch in &batches {
            assert!(batch.len() <= DEFAULT_MAX_SYNC_SNIPPETS_PER_REQUEST);
        }
    }

    #[test]
    fn test_build_upload_batches_exact_boundary_fit() {
        // Use a very small ceiling to force multiple batches.
        let snippets: Vec<_> = (0..3)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 200))
            .collect();
        // Measure the size of one snippet in a SyncRequest.
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![snippets[0].clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let single_size = one_request.encoded_len();
        // Set ceiling to exactly fit one snippet.
        let batches = build_upload_batches(snippets, "lib", 0, 0, 1000, single_size).unwrap();
        assert_eq!(batches.len(), 3);
        for batch in &batches {
            assert_eq!(batch.len(), 1);
        }
    }

    #[test]
    fn test_build_upload_batches_one_byte_over_starts_new_batch() {
        let snippets: Vec<_> = (0..3)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 200))
            .collect();
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![snippets[0].clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let single_size = one_request.encoded_len();
        // Ceiling allows one but not two.
        let batches = build_upload_batches(snippets, "lib", 0, 0, 1000, single_size + 1).unwrap();
        // Two snippets fit in one batch (their combined size <= single_size + 1),
        // third goes to a new batch.
        assert!(batches.len() >= 2);
    }

    #[test]
    fn test_build_upload_batches_oversized_single_item() {
        // Use a ceiling smaller than a typical snippet request.
        let snippets = vec![make_encrypted_snippet("huge", 100_000)];
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![snippets[0].clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let single_size = one_request.encoded_len();
        // Set ceiling to half the single item size so it's definitely too large.
        let ceiling = single_size / 2;
        let result = build_upload_batches(snippets, "lib", 0, 0, 1000, ceiling);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            SnipError::SyncFailure {
                kind: SyncFailureKind::RequestTooLarge,
                ..
            }
        ));
        let msg = err.to_string();
        assert!(msg.contains("huge"));
        assert!(msg.contains("exceeds request ceiling"));
    }

    #[test]
    fn test_build_upload_batches_oversized_after_small_fails() {
        // A small item followed by an oversized item must fail before any send.
        let snippets = vec![
            make_encrypted_snippet("small", 100),
            make_encrypted_snippet("huge", 100_000),
        ];
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![snippets[0].clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let small_size = one_request.encoded_len();
        // Ceiling fits the small item but not the oversized one.
        let ceiling = small_size + 10;
        let result = build_upload_batches(snippets, "lib", 0, 0, 1000, ceiling);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            SnipError::SyncFailure {
                kind: SyncFailureKind::RequestTooLarge,
                ..
            }
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("huge"),
            "error should name the oversized snippet"
        );
    }

    #[test]
    fn test_build_upload_batches_oversized_between_small_items_fails() {
        // An oversized item sandwiched between two small items must fail.
        let small = make_encrypted_snippet("small", 100);
        let huge = make_encrypted_snippet("huge", 100_000);
        let small2 = make_encrypted_snippet("small2", 100);
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![small.clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let small_size = one_request.encoded_len();
        let ceiling = small_size + 10;
        // Sort order: small, small2, huge — huge comes last so it's the
        // overflow singleton that gets re-validated.
        let mut snippets = vec![small, huge, small2];
        snippets.sort_by(|a, b| a.id.cmp(&b.id));
        let result = build_upload_batches(snippets, "lib", 0, 0, 1000, ceiling);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            SnipError::SyncFailure {
                kind: SyncFailureKind::RequestTooLarge,
                ..
            }
        ));
    }

    #[test]
    fn test_build_upload_batches_stable_id_ordering() {
        let snippets: Vec<_> = (0..10)
            .map(|i| make_encrypted_snippet(&format!("z{i}"), 100))
            .collect();
        let batches1 = build_upload_batches(
            snippets.clone(),
            "lib",
            0,
            0,
            1000,
            DEFAULT_CLIENT_REQUEST_CEILING,
        )
        .unwrap();
        let batches2 =
            build_upload_batches(snippets, "lib", 0, 0, 1000, DEFAULT_CLIENT_REQUEST_CEILING)
                .unwrap();
        let ids1: Vec<_> = batches1.iter().flatten().map(|s| &s.id).collect();
        let ids2: Vec<_> = batches2.iter().flatten().map(|s| &s.id).collect();
        assert_eq!(ids1, ids2);
    }

    #[test]
    fn test_build_upload_batches_metadata_overhead_included() {
        // Two snippets that individually fit but together with metadata exceed ceiling.
        let snippets: Vec<_> = (0..2)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 500))
            .collect();
        let one_request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![snippets[0].clone()],
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        let single_size = one_request.encoded_len();
        // Ceiling fits one but not two.
        let batches = build_upload_batches(snippets, "lib", 0, 0, 1000, single_size + 1).unwrap();
        // First batch has at most one snippet, second has the rest.
        assert!(batches.len() >= 2);
    }

    #[test]
    fn test_incremental_batch_size_matches_prost_encoded_length() {
        let snippets = vec![
            make_encrypted_snippet("a", 200),
            make_encrypted_snippet("b", 200),
            make_encrypted_snippet("c", 200),
        ];
        let estimated = sync_request_base_encoded_len("lib", 0, 0, 1000)
            + snippets
                .iter()
                .map(snippet_field_encoded_len)
                .sum::<usize>();
        let request = SyncRequest {
            api_key: String::new(),
            local_snippets: snippets,
            last_sync_timestamp: 0,
            last_sync_sequence: 0,
            library_id: "lib".to_string(),
            limit: 1000,
            offset: 0,
        };
        assert_eq!(estimated, request.encoded_len());
    }

    #[test]
    fn test_build_upload_batches_no_batch_exceeds_ceiling() {
        let snippets: Vec<_> = (0..20)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 300))
            .collect();
        let ceiling = DEFAULT_CLIENT_REQUEST_CEILING.min(2000);
        let batches = build_upload_batches(snippets, "lib", 0, 0, 1000, ceiling).unwrap();
        for (i, batch) in batches.iter().enumerate() {
            let request = SyncRequest {
                api_key: String::new(),
                local_snippets: batch.clone(),
                last_sync_timestamp: 0,
                last_sync_sequence: 0,
                library_id: "lib".to_string(),
                limit: 1000,
                offset: 0,
            };
            assert!(
                request.encoded_len() <= ceiling,
                "batch {} encoded size {} exceeds ceiling {}",
                i,
                request.encoded_len(),
                ceiling
            );
        }
    }

    #[test]
    fn test_build_upload_batches_every_batch_fits_both_envelopes() {
        // Every batch must fit SyncRequest (by construction) and
        // therefore also fits PushSnippetsRequest (which is smaller).
        let snippets: Vec<_> = (0..10)
            .map(|i| make_encrypted_snippet(&format!("s{i}"), 200))
            .collect();
        let ceiling = DEFAULT_CLIENT_REQUEST_CEILING.min(2000);
        let batches = build_upload_batches(snippets, "lib", 0, 0, 1000, ceiling).unwrap();
        assert!(batches.len() > 1, "need multiple batches for this test");
        for (i, batch) in batches.iter().enumerate() {
            let sync_req = SyncRequest {
                api_key: String::new(),
                local_snippets: batch.clone(),
                last_sync_timestamp: 0,
                last_sync_sequence: 0,
                library_id: "lib".to_string(),
                limit: 1000,
                offset: 0,
            };
            assert!(
                sync_req.encoded_len() <= ceiling,
                "batch {} SyncRequest size {} exceeds ceiling {}",
                i,
                sync_req.encoded_len(),
                ceiling
            );
            // PushSnippetsRequest is smaller; if it fits SyncRequest it
            // also fits PushSnippetsRequest.
            let push_req = PushSnippetsRequest {
                api_key: String::new(),
                library_id: "lib".to_string(),
                snippets: batch.clone(),
            };
            assert!(
                push_req.encoded_len() <= DEFAULT_CLIENT_REQUEST_CEILING,
                "batch {} PushSnippetsRequest size {} exceeds default ceiling",
                i,
                push_req.encoded_len(),
            );
        }
    }

    #[test]
    fn test_build_upload_batches_splits_many_large_snippets() {
        // Verify that many large snippets are split into multiple batches
        // under the default ceiling.
        let snippets: Vec<_> = (0..400)
            .map(|i| make_encrypted_snippet(&format!("mb-{i:04}", i = i), 10_000))
            .collect();
        let one_size = {
            let req = SyncRequest {
                api_key: String::new(),
                local_snippets: vec![snippets[0].clone()],
                last_sync_timestamp: 0,
                last_sync_sequence: 0,
                library_id: "lib".to_string(),
                limit: 1000,
                offset: 0,
            };
            req.encoded_len()
        };
        let batches =
            build_upload_batches(snippets, "lib", 0, 0, 1000, DEFAULT_CLIENT_REQUEST_CEILING)
                .unwrap();
        assert!(
            batches.len() > 1,
            "400 large snippets should produce multiple batches, got {} (one snippet = {} bytes, ceiling = {} bytes)",
            batches.len(),
            one_size,
            DEFAULT_CLIENT_REQUEST_CEILING,
        );
        // Every batch must fit the SyncRequest ceiling.
        for (i, batch) in batches.iter().enumerate() {
            let request = SyncRequest {
                api_key: String::new(),
                local_snippets: batch.clone(),
                last_sync_timestamp: 0,
                last_sync_sequence: 0,
                library_id: "lib".to_string(),
                limit: 1000,
                offset: 0,
            };
            assert!(
                request.encoded_len() <= DEFAULT_CLIENT_REQUEST_CEILING,
                "batch {} encoded size {} exceeds ceiling {}",
                i,
                request.encoded_len(),
                DEFAULT_CLIENT_REQUEST_CEILING
            );
        }
    }

    // ── Clock skew error mapping tests ─────────────────────────────

    #[test]
    fn test_clock_skew_invalid_argument_is_typed() {
        let error = grpc_error_to_snip_error(
            "sync",
            &tonic::Status::invalid_argument(
                "CLOCK_SKEW: updated_at is 742 seconds ahead of server time; synchronize the client clock and retry",
            ),
        );
        assert!(matches!(
            error,
            SnipError::SyncFailure {
                kind: SyncFailureKind::ClockSkew,
                ..
            }
        ));
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&error),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    #[test]
    fn test_non_clock_skew_invalid_argument_is_generic() {
        let error =
            grpc_error_to_snip_error("sync", &tonic::Status::invalid_argument("bad snippet id"));
        assert!(matches!(error, SnipError::Runtime { .. }));
    }

    /// A duplicate library name must arrive as a typed conflict, not as an
    /// untyped `Runtime`: the classification decides whether the auto-sync
    /// worker retries or waits for the user.
    #[test]
    fn test_already_exists_is_a_typed_conflict() {
        let error = grpc_error_to_snip_error(
            "Create library",
            &tonic::Status::already_exists("Library 'x' already exists"),
        );
        assert!(matches!(
            error,
            SnipError::SyncFailure {
                kind: SyncFailureKind::CreateLibraryConflict,
                ..
            }
        ));
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&error),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    /// A refused credential is a configuration problem, not a local failure.
    #[test]
    fn test_permission_denied_is_typed_as_authentication() {
        let error = grpc_error_to_snip_error(
            "Create library",
            &tonic::Status::permission_denied("permission denied"),
        );
        assert!(matches!(
            error,
            SnipError::SyncFailure {
                kind: SyncFailureKind::AuthenticationFailed,
                ..
            }
        ));
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&error),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    #[test]
    fn test_timestamp_text_without_clock_skew_marker_is_generic() {
        let error = grpc_error_to_snip_error(
            "sync",
            &tonic::Status::invalid_argument("updated_at field is malformed"),
        );
        assert!(matches!(error, SnipError::Runtime { .. }));
    }

    #[test]
    fn test_request_too_large_failure_class() {
        let err = SnipError::sync_failure(
            SyncFailureKind::RequestTooLarge,
            Some("snippet 'x' too large"),
        );
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&err),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    #[test]
    fn test_clock_skew_failure_class() {
        let err = SnipError::sync_failure(
            SyncFailureKind::ClockSkew,
            Some("updated_at is 742 seconds ahead"),
        );
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&err),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    // ── Typed batch-context unit tests ─────────────────────────────
    // These tests exercise the private `add_batch_context` helper used
    // by the multi-batch loop. They previously lived in
    // `tests/sync_multibatch.rs` and were moved here to keep the helper
    // private.

    #[test]
    fn test_batch_context_preserves_clock_skew() {
        let err = SnipError::sync_failure(
            SyncFailureKind::ClockSkew,
            Some("updated_at is 742 seconds ahead"),
        );
        let contextualized = add_batch_context(err, 2, 5);

        match &contextualized {
            SnipError::SyncFailure { kind, detail } => {
                assert!(
                    matches!(kind, SyncFailureKind::ClockSkew),
                    "expected ClockSkew, got {kind:?}"
                );
                let detail = detail.as_deref().expect("detail should be present");
                assert!(
                    detail.contains("batch 2/5"),
                    "detail should include batch context: {detail}"
                );
                assert!(
                    detail.contains("742 seconds"),
                    "detail should preserve original message: {detail}"
                );
            }
            other => panic!("expected SyncFailure(ClockSkew), got {other:?}"),
        }

        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&contextualized),
            crate::sync_failure::FailureClass::Configuration
        );
    }

    #[test]
    fn test_batch_context_preserves_timeout() {
        let err = SnipError::sync_failure(SyncFailureKind::Timeout, Some("deadline exceeded"));
        let contextualized = add_batch_context(err, 1, 3);

        match &contextualized {
            SnipError::SyncFailure { kind, detail } => {
                assert!(
                    matches!(kind, SyncFailureKind::Timeout),
                    "expected Timeout, got {kind:?}"
                );
                let detail = detail.as_deref().expect("detail should be present");
                assert!(
                    detail.contains("batch 1/3"),
                    "detail should include batch context: {detail}"
                );
                assert!(
                    detail.contains("deadline exceeded"),
                    "detail should preserve original message: {detail}"
                );
            }
            other => panic!("expected SyncFailure(Timeout), got {other:?}"),
        }
    }

    #[test]
    fn test_batch_context_preserves_runtime_variant() {
        let err = SnipError::runtime_error("test op", Some("something broke"));
        let contextualized = add_batch_context(err, 3, 4);

        match &contextualized {
            SnipError::Runtime { message, detail } => {
                assert!(
                    message.contains("batch 3/4"),
                    "message should include batch context: {message}"
                );
                assert!(
                    message.contains("test op"),
                    "message should preserve the original error message: {message}"
                );
                assert_eq!(detail.as_deref(), Some("something broke"));
            }
            other => panic!("expected Runtime variant to be preserved, got {other:?}"),
        }

        // Re-wrapping as SyncRequestFailed would classify this as Transient
        // and retry a persistent fault forever; Runtime must stay Internal.
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&contextualized),
            crate::sync_failure::FailureClass::Internal
        );
    }

    // ── All-encryption-failed regression ───────────────────────────
    // Drives the same prepared-zero-batch pull path as production but
    // with an encrypt closure that always fails. Verifies:
    // - no panic,
    // - all failed local IDs in skipped_ids,
    // - skipped_count matches,
    // - remote snippets still returned,
    // - zero prepared batches still contact the real in-process server.

    #[tokio::test(flavor = "multi_thread")]
    async fn test_all_encryption_failed_accounting() {
        let service = snip_sync::test_helpers::build_test_service().await;
        let (addr, server_task, _captured) =
            snip_sync::test_helpers::start_test_server(service).await;
        let server_url = format!("http://{addr}");

        let (api_key, device_id) = SyncClient::register(server_url.clone())
            .await
            .expect("register should succeed");

        // Seed the server with some snippets via a normal sync.
        let mut setup_client = build_sync_client(&server_url, &api_key).await;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let seed_snippets: Vec<crate::proto::Snippet> = (0..5)
            .map(|i| crate::proto::Snippet {
                id: format!("remote-{i}"),
                description: format!("remote snippet {i}"),
                command: format!("echo remote-{i}"),
                tags: vec![],
                created_at: now,
                updated_at: now,
                device_id: device_id.clone(),
                deleted: false,
                encrypted: false,
            })
            .collect();
        let seed_resp = setup_client
            .sync_encrypted(seed_snippets, 0, "")
            .await
            .expect("seed sync should succeed");
        assert!(seed_resp.success);

        // Now attempt a sync where all local encryption fails.
        let local_snippets: Vec<crate::proto::Snippet> = (0..3)
            .map(|i| crate::proto::Snippet {
                id: format!("local-fail-{i}"),
                description: format!("local snippet {i}"),
                command: format!("echo local-{i}"),
                tags: vec![],
                created_at: now,
                updated_at: now,
                device_id: device_id.clone(),
                deleted: false,
                encrypted: false,
            })
            .collect();

        let mut client = build_sync_client(&server_url, &api_key).await;
        let response = client
            .sync_encrypted_with_test_encrypt(local_snippets, 0, "", TEST_BYTE_CEILING, |_s| {
                Err(SnipError::runtime_error(
                    "encrypt",
                    Some("injected failure"),
                ))
            })
            .await
            .expect("sync should not panic even when all encryption fails");

        // All local snippets should be in skipped_ids.
        assert_eq!(
            response.skipped_ids.len(),
            3,
            "all 3 local snippet IDs should be in skipped_ids"
        );
        for i in 0..3 {
            let expected_id = format!("local-fail-{i}");
            assert!(
                response.skipped_ids.contains(&expected_id),
                "skipped_ids should contain {expected_id}"
            );
        }
        assert_eq!(response.skipped_count, 3, "skipped_count should be 3");

        // Remote snippets should still be returned.
        assert_eq!(
            response.snippets.len(),
            5,
            "remote snippets should still be returned despite local encryption failure"
        );

        // Overall success is true because server returned snippets even
        // though all local encryption failed. The success flag reflects
        // whether any usable data was exchanged, not whether local
        // encryption succeeded.
        assert!(
            response.success,
            "success should be true when server returned snippets"
        );

        server_task.abort();
    }

    const TEST_BYTE_CEILING: usize = 100 * 1024; // 100 KiB

    // ── Encryption budget tests ─────────────────────────────────────

    fn expired_limits() -> SyncRunLimits {
        SyncRunLimits {
            deadline: std::time::Instant::now(),
            request_timeout: Duration::from_secs(30),
        }
    }

    #[test]
    fn encryption_budget_exhaustion_fails_with_the_typed_timeout() {
        let snippets = vec![make_encrypted_snippet("budget-1", 8)];

        let error = encrypt_snippets("api-key", &snippets, Some(expired_limits()))
            .expect_err("an exhausted budget must abort the encryption batch");

        match &error {
            SnipError::SyncFailure { kind, detail } => {
                assert!(
                    matches!(kind, SyncFailureKind::Timeout),
                    "expected the typed timeout failure, got {kind:?}"
                );
                assert!(
                    detail
                        .as_deref()
                        .unwrap_or_default()
                        .contains("during snippet encryption"),
                    "unexpected failure detail: {detail:?}"
                );
            }
            other => panic!("expected a SyncFailure, got {other:?}"),
        }
        assert_eq!(
            crate::sync_failure::FailureClass::from_error(&error),
            crate::sync_failure::FailureClass::Transient,
            "the timeout must keep its transient classification"
        );
    }

    #[test]
    fn encryption_budget_stops_before_any_derivation() {
        use std::cell::Cell;

        let derivations = Cell::new(0usize);
        let snippets = vec![
            make_encrypted_snippet("budget-1", 8),
            make_encrypted_snippet("budget-2", 8),
        ];

        let result = encrypt_snippets_with(&snippets, Some(expired_limits()), |snippet| {
            derivations.set(derivations.get() + 1);
            Ok(snippet.clone())
        });

        assert!(
            result.is_err(),
            "the batch must fail once the budget is gone"
        );
        assert_eq!(
            derivations.get(),
            0,
            "no snippet may be encrypted once the budget is exhausted"
        );
    }

    #[test]
    fn encryption_with_a_live_or_unbounded_budget_encrypts_every_snippet() {
        let snippets = vec![
            make_encrypted_snippet("live-1", 8),
            make_encrypted_snippet("live-2", 8),
        ];

        let live = SyncRunLimits {
            deadline: std::time::Instant::now() + Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
        };
        let (encrypted, failed) =
            encrypt_snippets_with(&snippets, Some(live), |snippet| Ok(snippet.clone()))
                .expect("a live budget must not abort the batch");
        assert_eq!(encrypted.len(), 2);
        assert!(failed.is_empty());

        let (encrypted, failed) =
            encrypt_snippets_with(&snippets, None, |snippet| Ok(snippet.clone()))
                .expect("an unbounded manual sync must not abort the batch");
        assert_eq!(encrypted.len(), 2);
        assert!(failed.is_empty());
    }

    // ── Shared request codec tests ──────────────────────────────────

    #[test]
    fn shared_request_codec_encodes_the_same_bytes_as_prost() {
        let request = SyncRequest {
            api_key: String::new(),
            local_snippets: vec![make_encrypted_snippet("shared-1", 128)],
            last_sync_timestamp: 42,
            last_sync_sequence: 7,
            library_id: "library".to_string(),
            limit: 100,
            offset: 7,
        };

        // Drive the shared encoder through tonic's own request body so the
        // gRPC framing is included.
        let body = tonic::codec::EncodeBody::new_client(
            SharedSyncRequestEncoder,
            tonic::codegen::tokio_stream::iter(vec![Ok(std::sync::Arc::new(request.clone()))]),
            None,
            None,
        );
        let mut body = std::pin::pin!(body);
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let frame = match tonic::codegen::Body::poll_frame(body.as_mut(), &mut context) {
            std::task::Poll::Ready(Some(Ok(frame))) => frame,
            other => panic!("unexpected poll result: {other:?}"),
        };
        let framed = frame.into_data().expect("the frame must carry data");
        let framed: &[u8] = framed.as_ref();

        let expected_message = prost::Message::encode_to_vec(&request);
        // gRPC framing: one compression flag byte plus a big-endian length.
        assert_eq!(framed[0], 0, "the message must not be compressed");
        let length = u32::from_be_bytes([framed[1], framed[2], framed[3], framed[4]]) as usize;
        assert_eq!(length, expected_message.len());
        assert_eq!(
            &framed[5..],
            expected_message.as_slice(),
            "the shared codec must produce the same bytes as the standard prost encoding"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_rpc_delivers_the_uploaded_payload() {
        let service = snip_sync::test_helpers::build_test_service().await;
        let (addr, server_task, _captured) =
            snip_sync::test_helpers::start_test_server(service).await;
        let server_url = format!("http://{addr}");

        let (api_key, device_id) = SyncClient::register(server_url.clone())
            .await
            .expect("register should succeed");
        let mut client = build_sync_client(&server_url, &api_key).await;

        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let local_snippets: Vec<crate::proto::Snippet> = (0..3)
            .map(|index| crate::proto::Snippet {
                id: format!("shared-{index}"),
                description: format!("shared snippet {index}"),
                command: format!("echo shared-{index}"),
                tags: vec!["tag".to_string()],
                created_at: now,
                updated_at: now,
                device_id: device_id.clone(),
                deleted: false,
                encrypted: false,
            })
            .collect();

        let response = client
            .sync_encrypted(local_snippets, 0, "")
            .await
            .expect("sync through the shared-request codec must succeed");

        // The server stored and returned the uploaded snippets, so the
        // request was framed and encoded exactly like the generated
        // client's.
        for index in 0..3 {
            let id = format!("shared-{index}");
            let snippet = response
                .snippets
                .iter()
                .find(|snippet| snippet.id == id)
                .unwrap_or_else(|| panic!("the server must return the uploaded snippet {id}"));
            assert_eq!(snippet.description, format!("shared snippet {index}"));
            assert_eq!(snippet.command, format!("echo shared-{index}"));
        }

        server_task.abort();
    }

    async fn build_sync_client(server_url: &str, api_key: &str) -> SyncClient {
        use crate::config::{AutoSyncFailureMode, SyncDirection, SyncSettings};

        let settings = SyncSettings {
            enabled: true,
            server_url: server_url.to_string(),
            api_key: api_key.to_string(),
            device_id: String::new(),
            sync_interval_minutes: 30,
            auto_sync: false,
            auto_sync_debounce_seconds: 2,
            auto_sync_failure: AutoSyncFailureMode::Warn,
            auto_sync_max_delay_seconds: None,
            auto_sync_timeout_seconds: None,
            sync_direction: SyncDirection::Bidirectional,
            clipboard_auto_clear_seconds: None,
            sync_limit: None,
            credential_revision: 0,
        };
        SyncClient::create(settings)
            .await
            .expect("SyncClient::create should succeed against a plaintext loopback server")
    }
}
