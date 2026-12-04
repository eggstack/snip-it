//! **Layer: Sync-Client**
//!
//! Sync orchestration and merge logic.
//!
//! Coordinates the bidirectional sync flow between local snippet libraries
//! and the remote server. Handles merge conflict resolution using
//! last-write-wins based on `updated_at` timestamps.

use crate::config::{SyncDirection, SyncSettings};
use crate::error::{SnipError, SnipResult};
use crate::library::{self, SequenceCursor, Snippet, Snippets, SyncCursorKind};
use crate::proto::Snippet as ProtoSnippet;
use crate::sync;
use crate::utils::atomic::{AtomicWriteOptions, Durability, atomic_replace};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, IsTerminal};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SyncRecoveryMarker {
    schema: u32,
    local_library_name: String,
    #[serde(default)]
    local_library_id: String,
    #[serde(default)]
    server_library_id: Option<String>,
    created_at_unix_ms: i64,
    phase: RecoveryPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum RecoveryPhase {
    Creating,
    RemoteCreated,
    Linked,
}

struct KeyCacheGuard;

impl Drop for KeyCacheGuard {
    fn drop(&mut self) {
        crate::encryption::clear_key_cache();
    }
}

fn recovery_marker_path(libraries_dir: &Path, library_name: &str) -> std::path::PathBuf {
    libraries_dir.join(format!("{library_name}.sync_recovery"))
}

fn write_recovery_marker(path: &Path, marker: &SyncRecoveryMarker) -> SnipResult<()> {
    let bytes = toml::to_string_pretty(marker).map_err(|e| {
        SnipError::runtime_error("serialize sync recovery marker", Some(&e.to_string()))
    })?;
    atomic_replace(
        path,
        bytes.as_bytes(),
        &AtomicWriteOptions::for_durability(Durability::DurableUserData),
    )?;
    Ok(())
}

fn read_recovery_marker(path: &Path) -> SnipResult<SyncRecoveryMarker> {
    let content = fs::read_to_string(path)
        .map_err(|e| SnipError::io_error("read sync recovery marker", path, e))?;
    toml::from_str(&content)
        .map_err(|e| SnipError::runtime_error("invalid sync recovery marker", Some(&e.to_string())))
}

fn normalized_library_name(name: &str) -> String {
    name.to_lowercase().replace(' ', "-")
}

/// Handles "Library not found" recovery by re-creating the server library
/// and retrying the sync operation.
fn handle_library_not_found(
    lib_name: &str,
    lib_path: &std::path::Path,
    snippets: &Snippets,
    client: &mut sync::SyncClient,
    mgr: &mut library::LibraryManager,
    runtime: &tokio::runtime::Runtime,
    status: &mut SyncStatus,
    results: &mut Vec<(String, bool, String)>,
) {
    debug_assert!(
        !lib_name.contains('/') && !lib_name.contains('\\'),
        "library name must not contain path separators"
    );
    tracing::info!(library = %lib_name, "Server library deleted, re-creating on server");
    let normalized_name = normalized_library_name(lib_name);

    let Some(recovery_dir) = lib_path.parent() else {
        tracing::error!(library = %lib_name, "Cannot create recovery marker: path has no parent");
        status.failed += 1;
        results.push((
            lib_name.to_string(),
            false,
            "Recovery path has no parent".to_string(),
        ));
        return;
    };
    let recovery_marker = recovery_marker_path(recovery_dir, lib_name);
    let mut marker = match fs::symlink_metadata(&recovery_marker) {
        Ok(_) => match read_recovery_marker(&recovery_marker) {
            Ok(marker) => marker,
            Err(e) => {
                tracing::error!(library = %lib_name, error = %e, "Recovery marker is corrupt; refusing blind recreation");
                status.failed += 1;
                results.push((lib_name.to_string(), false, e.to_string()));
                return;
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => SyncRecoveryMarker {
            schema: 1,
            local_library_name: lib_name.to_string(),
            local_library_id: mgr
                .get_library_by_filename(lib_name)
                .map(|lib| lib.library_id.clone())
                .unwrap_or_default(),
            server_library_id: None,
            created_at_unix_ms: (time::OffsetDateTime::now_utc()
                .unix_timestamp_nanos()
                .div_euclid(1_000_000)) as i64,
            phase: RecoveryPhase::Creating,
        },
        Err(error) => {
            let e = SnipError::io_error("inspect sync recovery marker", &recovery_marker, error);
            tracing::error!(library = %lib_name, error = %e, "Recovery marker lookup failed closed");
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        }
    };

    let Some(local_meta) = mgr.get_library_by_filename(lib_name) else {
        let e = SnipError::runtime_error(
            "Sync recovery identity mismatch",
            Some("local library is not registered"),
        );
        status.failed += 1;
        results.push((lib_name.to_string(), false, e.to_string()));
        return;
    };
    let marker_stem = recovery_marker
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".sync_recovery"));
    // The marker is bound to this local library either by the identity
    // captured when it was written, or — after a relink — by the server
    // linkage that relink established. `relink_server_library` rewrites the
    // local `library_id` to the server id, so a marker persisted before the
    // relink still carries the pre-recovery identity; refusing it would
    // strand the recovery forever.
    let marker_identity_ok = marker.local_library_id.is_empty()
        || marker.local_library_id == local_meta.library_id
        || marker
            .server_library_id
            .as_deref()
            .is_some_and(|server_id| local_meta.server_id.as_deref() == Some(server_id));
    let identity_ok = marker.schema == 1
        && normalized_library_name(&marker.local_library_name) == normalized_name
        && marker_stem == Some(lib_name)
        && marker_identity_ok
        && lib_path.exists();
    if !identity_ok {
        let e = SnipError::runtime_error(
            "Sync recovery identity mismatch",
            Some("marker identity does not match the current local library"),
        );
        tracing::error!(library = %lib_name, error = %e, "Refusing mismatched recovery marker");
        status.failed += 1;
        results.push((lib_name.to_string(), false, e.to_string()));
        return;
    }

    // Keep the marker bound to the library's current identity. The write
    // below persists it.
    marker.local_library_id = local_meta.library_id.clone();

    let already_linked = marker.phase == RecoveryPhase::Linked;
    if already_linked {
        let Some(server_id) = marker.server_library_id.as_deref() else {
            let e = SnipError::runtime_error(
                "Invalid linked recovery marker",
                Some("missing server library ID"),
            );
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        };
        if local_meta.server_id.as_deref() != Some(server_id) || local_meta.library_id != server_id
        {
            let e = SnipError::runtime_error(
                "Sync recovery identity mismatch",
                Some("linked marker does not match local linkage"),
            );
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        }
    }

    if let Err(e) = write_recovery_marker(&recovery_marker, &marker) {
        tracing::error!(library = %lib_name, error = %e, "Failed to persist recovery marker; refusing remote recreation");
        status.failed += 1;
        results.push((lib_name.to_string(), false, e.to_string()));
        return;
    }

    let server_lib = if already_linked {
        let Some(server_id) = marker.server_library_id.clone() else {
            let e = SnipError::runtime_error(
                "Invalid linked recovery marker",
                Some("missing server library ID"),
            );
            tracing::error!(library = %lib_name, error = %e, "Refusing recovery with missing server library ID");
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        };
        crate::proto::Library {
            id: server_id,
            name: normalized_name.clone(),
            created_at: 0,
            snippet_count: 0,
        }
    } else if let Some(server_id) = marker.server_library_id.clone() {
        crate::proto::Library {
            id: server_id,
            name: normalized_name.clone(),
            created_at: 0,
            snippet_count: 0,
        }
    } else {
        let existing = match runtime.block_on(client.list_libraries()) {
            Ok(libraries) => libraries
                .into_iter()
                .filter(|lib| normalized_library_name(&lib.name) == normalized_name)
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::error!(library = %lib_name, error = %e, "Could not inspect remote libraries during recovery");
                status.failed += 1;
                results.push((lib_name.to_string(), false, e.to_string()));
                return;
            }
        };

        match existing.as_slice() {
            [server_lib] => server_lib.clone(),
            [] => match runtime.block_on(client.create_library(&normalized_name)) {
                Ok(server_lib) => server_lib,
                Err(e) => {
                    tracing::error!(library = %lib_name, error = %e, "Failed to re-create library on server");
                    status.failed += 1;
                    results.push((
                        lib_name.to_string(),
                        false,
                        format!("Library deleted and re-creation failed: {e}"),
                    ));
                    return;
                }
            },
            _ => {
                let e = SnipError::runtime_error(
                    "Ambiguous remote library recovery",
                    Some(&format!(
                        "multiple remote libraries normalize to '{normalized_name}'"
                    )),
                );
                tracing::error!(library = %lib_name, error = %e, "Refusing ambiguous recovery");
                status.failed += 1;
                results.push((lib_name.to_string(), false, e.to_string()));
                return;
            }
        }
    };

    marker.server_library_id = Some(server_lib.id.clone());
    marker.phase = RecoveryPhase::RemoteCreated;
    if let Err(e) = write_recovery_marker(&recovery_marker, &marker) {
        tracing::error!(library = %lib_name, error = %e, "Failed to persist recovered server ID");
        status.failed += 1;
        results.push((lib_name.to_string(), false, e.to_string()));
        return;
    }

    if !already_linked {
        if let Err(e) = mgr.relink_server_library(lib_name, &server_lib.id, Some(0)) {
            tracing::error!(library = %lib_name, error = %e, "Failed to persist recovered library linkage");
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        }
        // The relink rewrote the local library identity. Refresh the marker so
        // the identity check on the next run still matches the library.
        marker.local_library_id = mgr
            .get_library_by_filename(lib_name)
            .map(|lib| lib.library_id.clone())
            .unwrap_or_default();
        marker.phase = RecoveryPhase::Linked;
        if let Err(e) = write_recovery_marker(&recovery_marker, &marker) {
            tracing::error!(library = %lib_name, error = %e, "Failed to persist linked recovery state");
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
            return;
        }
    }

    tracing::info!(library = %lib_name, server_id = %server_lib.id, "Re-created and relinked library");
    let local_snippets_for_retry: Vec<ProtoSnippet> =
        snippets.snippets.iter().map(to_proto_snippet).collect();
    let retry_result =
        runtime.block_on(client.sync_encrypted(local_snippets_for_retry, 0, &server_lib.id));
    match retry_result {
        Ok(retry_response) if retry_response.success => {
            let server_snippets = retry_response.snippets;
            match merge_and_save(lib_path, lib_name, &server_snippets) {
                Ok((_merged, _backup, _conflicts)) => {
                    // `success` does not imply a clean upload: the server
                    // reports refused rows in `skipped_ids` without flipping
                    // it, and a freshly re-created library returns no server
                    // rows at all. Advancing the watermark or removing the
                    // recovery marker here would leave no durable trace that
                    // records were dropped, so they would never be retried.
                    let has_failures = retry_response.skipped_count > 0;
                    // The server library was re-created, so its sequence
                    // space starts from scratch: the stored sequence cursor
                    // points into a library that no longer exists and is
                    // cleared rather than advanced. The recorded cursor kind
                    // returns to unknown, so the next pulling sync bootstraps
                    // against the new library.
                    if !has_failures
                        && let Err(e) = mgr.update_sync_cursors(
                            lib_name,
                            retry_response.server_timestamp,
                            SyncCursorKind::Unknown,
                            SequenceCursor::Reset,
                        )
                    {
                        status.failed += 1;
                        results.push((lib_name.to_string(), false, e.to_string()));
                        return;
                    }
                    if !has_failures
                        && recovery_marker.exists()
                        && let Err(e) = fs::remove_file(&recovery_marker)
                    {
                        tracing::warn!(library = %lib_name, error = %e, "Failed to remove recovery marker");
                    }
                    status.add_pulled(server_snippets.len());
                    if has_failures {
                        status.failed += 1;
                        results.push((
                            lib_name.to_string(),
                            false,
                            format!(
                                "Re-linked; {} snippets skipped (will retry)",
                                retry_response.skipped_count
                            ),
                        ));
                    } else {
                        results.push((
                            lib_name.to_string(),
                            true,
                            "Re-linked and synced".to_string(),
                        ));
                    }
                }
                Err(e) => {
                    status.failed += 1;
                    results.push((lib_name.to_string(), false, e.to_string()));
                }
            }
        }
        Ok(retry_response) => {
            status.failed += 1;
            results.push((lib_name.to_string(), false, retry_response.message));
        }
        Err(e) => {
            status.failed += 1;
            results.push((lib_name.to_string(), false, e.to_string()));
        }
    }
}

fn check_and_complete_recovery_markers(
    libraries_dir: &Path,
    client: &mut sync::SyncClient,
    mgr: &mut library::LibraryManager,
    runtime: &tokio::runtime::Runtime,
    status: &mut SyncStatus,
    results: &mut Vec<(String, bool, String)>,
) -> SnipResult<HashSet<String>> {
    let mut completed = HashSet::new();
    let entries = match fs::read_dir(libraries_dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(error = %e, path = %libraries_dir.display(), "Failed to read libraries directory for recovery marker check");
            return Ok(completed);
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "skipping unreadable libraries entry during recovery scan");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "sync_recovery") {
            let Some(stem) = path.file_stem() else {
                continue;
            };
            let lib_name = stem.to_string_lossy();
            match read_recovery_marker(&path) {
                Ok(_marker) => {
                    let lib_name = lib_name.to_string();
                    let lib_path = libraries_dir.join(format!("{lib_name}.toml"));
                    if !lib_path.exists() {
                        tracing::error!(library = %lib_name, "Recovery marker has no local library; preserving marker");
                        continue;
                    }
                    let snippets = match library::load_library(&lib_path) {
                        Ok(snippets) => snippets,
                        Err(error) => {
                            tracing::error!(library = %lib_name, %error, "Could not load library for recovery");
                            status.failed += 1;
                            results.push((lib_name, false, error.to_string()));
                            continue;
                        }
                    };
                    let before = results.len();
                    handle_library_not_found(
                        &lib_name, &lib_path, &snippets, client, mgr, runtime, status, results,
                    );
                    if results.len() > before
                        && results.last().is_some_and(|(_, success, _)| *success)
                    {
                        completed.insert(lib_name);
                    }
                }
                Err(e) => {
                    tracing::error!(library = %lib_name, error = %e, "Recovery marker is corrupt and was preserved")
                }
            }
        }
    }
    Ok(completed)
}

/// Converts a local record to the wire message.
///
/// A free function rather than `impl From<&Snippet> for ProtoSnippet`: both
/// types are foreign to this crate now that the record lives in `snip-format`,
/// and the orphan rule forbids that impl.
fn to_proto_snippet(snippet: &Snippet) -> ProtoSnippet {
    ProtoSnippet {
        id: snippet.id.clone(),
        description: snippet.description.clone(),
        command: snippet.command.clone(),
        tags: snippet.tags.clone(),
        created_at: snippet.created_at,
        updated_at: snippet.updated_at,
        device_id: snippet.device_id.clone(),
        deleted: snippet.deleted,
        encrypted: false,
    }
}

/// Read the library's server linkage and both sync cursors.
///
/// Returns the library id, the timestamp cursor, and the server-assigned
/// write-sequence cursor. A library that has never synced on the sequence
/// path has no sequence cursor and sends zero, which keeps the server on
/// the timestamp filter.
fn get_library_sync_info(
    mgr: &mut library::LibraryManager,
    lib_name: &str,
) -> (String, i64, i64, SyncCursorKind) {
    match mgr.get_library_by_filename(lib_name) {
        Some(l) => {
            let id = l.library_id.clone();
            let server_id = l.server_id.clone();
            let last_sync = l.last_sync.unwrap_or(0);
            let last_sync_sequence = l.last_sync_sequence.unwrap_or(0);
            let sync_cursor_kind = l.sync_cursor_kind;
            if server_id.as_deref() != Some(id.as_str()) {
                tracing::warn!(
                    "Library '{}' has library_id '{}' but server_id '{:?}' — possible stale config",
                    lib_name,
                    id,
                    server_id
                );
                if let Some(server_id) = server_id {
                    if let Err(e) = mgr.relink_server_library(lib_name, &server_id, Some(last_sync))
                    {
                        tracing::error!(library = %lib_name, error = %e, "Failed to repair stale library linkage");
                    }
                    // The relink points the library at a different server-side
                    // library, so the stored sequence cursor no longer applies
                    // and the recorded cursor kind is reset. Report the state
                    // that is now on disk, not the one that was replaced.
                    return (server_id, last_sync, 0, SyncCursorKind::Unknown);
                }
                // Without an authoritative server ID, return an empty ID so
                // the caller follows the normal create/re-link path.
                return (
                    String::new(),
                    last_sync,
                    last_sync_sequence,
                    sync_cursor_kind,
                );
            }
            (id, last_sync, last_sync_sequence, sync_cursor_kind)
        }
        None => (String::new(), 0, 0, SyncCursorKind::Unknown),
    }
}

/// The client's stored cursor state for one library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClientCursor {
    /// Which cursor the server is serving.
    kind: SyncCursorKind,
    /// The stored write-sequence cursor, if the client holds one.
    sequence: Option<i64>,
}

/// The cursors one sync request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestCursors {
    /// `last_sync_timestamp`: zero means "no timestamp cursor".
    timestamp: i64,
    /// `last_sync_sequence`: zero means "no sequence cursor".
    sequence: i64,
}

/// Choose the cursors for one sync request.
///
/// The three request shapes the server distinguishes are: a sequence delta
/// (a non-zero sequence cursor), a timestamp delta (a non-zero timestamp
/// cursor), and a full sync (neither). Only the full sync delivers the
/// complete library, so it is the only shape whose watermark the client may
/// adopt — which is why it is the bootstrap.
///
/// `pulls` is false for a push-only sync. Such a sync discards the rows the
/// server returns, so it must not bootstrap (that would download the whole
/// library for nothing) and it must not advance a sequence cursor.
fn request_cursors(state: ClientCursor, timestamp: i64, pulls: bool) -> RequestCursors {
    match state.kind {
        SyncCursorKind::Unknown if pulls => RequestCursors {
            timestamp: 0,
            sequence: 0,
        },
        SyncCursorKind::Sequence => RequestCursors {
            timestamp,
            sequence: state.sequence.unwrap_or(0),
        },
        _ => RequestCursors {
            timestamp,
            sequence: 0,
        },
    }
}

/// Apply the server's answer to the client's cursor state.
///
/// `merged` is true when the client merged the rows the server returned. A
/// push-only sync does not merge them, so it must neither adopt nor advance a
/// sequence cursor: the watermark covers rows the client never received, and
/// adopting it would skip them forever.
///
/// The two server answers a sequence-path client can see are now distinct:
/// "the server sent no sequence" (zero) and "the sequence did not advance"
/// (the same value it was given). The first drops the client back onto the
/// timestamp path; the second leaves the stored cursor where it is.
fn apply_server_sequence(
    before: ClientCursor,
    server_sequence: i64,
    merged: bool,
) -> (SyncCursorKind, SequenceCursor) {
    if !merged {
        // The client discarded the server's rows. The cursor stays where it
        // was, so the next pulling sync re-requests the same range.
        return (before.kind, SequenceCursor::Keep);
    }
    match before.kind {
        // The request was the bootstrap full sync, so the client now holds
        // the complete library and the watermark is adoptable.
        SyncCursorKind::Unknown => {
            if server_sequence != 0 {
                (
                    SyncCursorKind::Sequence,
                    SequenceCursor::Advance(server_sequence),
                )
            } else {
                // The server does not serve a sequence. Stay on the timestamp
                // path and do not repeat the bootstrap.
                (SyncCursorKind::Timestamp, SequenceCursor::Keep)
            }
        }
        // A timestamp delta is answered with zero by rule, so the client
        // stays on the timestamp path.
        SyncCursorKind::Timestamp => (SyncCursorKind::Timestamp, SequenceCursor::Keep),
        SyncCursorKind::Sequence => {
            if server_sequence != 0 {
                // The server answered on the sequence path. An unchanged
                // value means the sequence did not advance, not that the
                // server stopped serving one.
                (
                    SyncCursorKind::Sequence,
                    SequenceCursor::Advance(server_sequence),
                )
            } else {
                // The server stopped serving a sequence: fall back to the
                // timestamp cursor and drop the stored one.
                (SyncCursorKind::Timestamp, SequenceCursor::Reset)
            }
        }
    }
}

fn ensure_sync_configured(settings: &SyncSettings) -> bool {
    if !settings.enabled {
        tracing::warn!("Sync is not enabled. Configure sync settings first.");
        return false;
    }
    if settings.api_key.is_empty() {
        tracing::warn!("Sync is enabled but no API key configured");
        return false;
    }
    true
}

fn check_server_health(
    runtime: &tokio::runtime::Runtime,
    client: &mut sync::SyncClient,
    server_url: &str,
) -> SnipResult<()> {
    match runtime.block_on(client.health_check()) {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::error!("Server is not reachable at {}", server_url);
            Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::HealthCheckFailed,
                None,
            ))
        }
        Err(error) => Err(error),
    }
}

/// Synchronizes premade libraries from the server to the local filesystem.
///
/// Downloads any premade libraries that don't already exist locally.
/// Returns an error if the sync client cannot be created or if any downloads fail.
pub fn run_premade_sync(
    sync_settings: &SyncSettings,
    runtime: &tokio::runtime::Runtime,
) -> SnipResult<()> {
    if !sync_settings.enabled || sync_settings.api_key.is_empty() {
        return Ok(());
    }

    let mut client = match runtime.block_on(sync::SyncClient::create(sync_settings.clone())) {
        Ok(c) => c,
        Err(e) => {
            return Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::ConnectFailed,
                Some(&e.to_string()),
            ));
        }
    };

    let libs = match runtime.block_on(client.list_premade_libraries()) {
        Ok(libs) => libs,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to list premade libraries");
            return Ok(());
        }
    };

    if libs.is_empty() {
        return Ok(());
    }

    let mgr = match library::LibraryManager::new() {
        Ok(m) => m,
        Err(e) => {
            return Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::LibraryManagerInitFailed,
                Some(&e.to_string()),
            ));
        }
    };

    let mut premade_results: Vec<(String, bool, String)> = Vec::new();

    for lib in libs {
        if mgr.premade_exists(&lib.filename) {
            continue;
        }

        match runtime.block_on(client.get_premade_library(&lib.filename)) {
            Ok(content) => match mgr.save_premade_library(&lib.filename, &content) {
                Ok(path) => {
                    premade_results.push((lib.filename, true, path.display().to_string()));
                }
                Err(e) => {
                    premade_results.push((lib.filename, false, e.to_string()));
                }
            },
            Err(e) => {
                premade_results.push((lib.filename, false, e.to_string()));
            }
        }
    }

    if !premade_results.is_empty() {
        println!("\nPremade libraries:");
        for (name, success, msg) in &premade_results {
            if *success {
                println!("  + {name} → {msg}");
            } else {
                println!("  ✗ {name}: {msg}");
            }
        }

        if premade_results.iter().any(|(_, success, _)| !success) {
            return Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::PremadePartialFailure,
                None,
            ));
        }
    }

    Ok(())
}

struct SyncStatus {
    pushed: u32,
    pulled: u32,
    conflicts: u32,
    failed: u32,
}

impl SyncStatus {
    fn new() -> Self {
        Self {
            pushed: 0,
            pulled: 0,
            conflicts: 0,
            failed: 0,
        }
    }

    fn add_pulled(&mut self, count: usize) {
        self.pulled = self
            .pulled
            .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
    }
}

fn merge_and_save(
    lib_path: &std::path::Path,
    lib_name: &str,
    server_snippets: &[ProtoSnippet],
) -> SnipResult<(Snippets, Option<String>, Vec<String>)> {
    // Derive the conflict list from the merge, not from the presence of a
    // foreign `device_id`. A row touched by another device is not an
    // overwrite: it can still resolve to the local copy (identical content, or
    // an older remote timestamp), and a remote tombstone is a deletion, not an
    // overwrite. Reporting those as "N snippets overwritten by another device"
    // made a read-only device report phantom overwrites on every sync.
    //
    // The merge is applied to the library as it is read under the local-data
    // lock, so a snippet created locally while the sync was in flight is not
    // dropped by the merge.
    let mut conflicting_ids: Vec<String> = Vec::new();
    let merged = library::update_library(lib_path, |snippets| {
        conflicting_ids = overwritten_by_remote(snippets, server_snippets);
        if !conflicting_ids.is_empty() {
            tracing::warn!(
                library = %lib_name,
                count = conflicting_ids.len(),
                "Device conflicts detected during merge"
            );
        }

        *snippets = merge_snippets(snippets, server_snippets);
        Ok(())
    })
    .map_err(|e| {
        SnipError::sync_failure(
            crate::error::SyncFailureKind::SaveMergedLibraryFailed,
            Some(&e.to_string()),
        )
    })?;

    Ok((merged, None, conflicting_ids))
}

/// Performs a full sync operation across one or more libraries.
///
/// Supports push-only, pull-only, and bidirectional modes. Creates server-side
/// libraries for any unlinked local libraries, then merges snippets using
/// last-write-wins conflict resolution.
pub fn run_sync(
    sync_settings: &SyncSettings,
    library_name: Option<&str>,
    push_only: bool,
    pull_only: bool,
    runtime: &tokio::runtime::Runtime,
) -> SnipResult<()> {
    run_sync_with_limits(
        sync_settings,
        library_name,
        push_only,
        pull_only,
        runtime,
        None,
    )
}

pub(crate) fn run_sync_with_limits(
    sync_settings: &SyncSettings,
    library_name: Option<&str>,
    push_only: bool,
    pull_only: bool,
    runtime: &tokio::runtime::Runtime,
    limits: Option<sync::SyncRunLimits>,
) -> SnipResult<()> {
    let _key_cache_guard = KeyCacheGuard;
    let direction = if push_only {
        SyncDirection::Push
    } else if pull_only {
        SyncDirection::Pull
    } else {
        SyncDirection::Bidirectional
    };

    if direction == SyncDirection::Push {
        tracing::warn!(
            "Push-only mode: local changes will be uploaded but remote changes from other devices \
             will NOT be downloaded. Use bidirectional sync for multi-device support."
        );
    }

    if !ensure_sync_configured(sync_settings) {
        return Err(SnipError::sync_failure(
            crate::error::SyncFailureKind::NotConfigured,
            None,
        ));
    }

    let mut client = runtime
        .block_on(sync::SyncClient::create_with_limits(
            sync_settings.clone(),
            limits,
        ))
        .map_err(|e| {
            SnipError::sync_failure(
                crate::error::SyncFailureKind::ConnectFailed,
                Some(&e.to_string()),
            )
        })?;

    check_server_health(runtime, &mut client, &sync_settings.server_url)?;

    let mut mgr = match library::LibraryManager::new() {
        Ok(m) => m,
        Err(e) => {
            return Err(SnipError::sync_failure(
                crate::error::SyncFailureKind::LibraryManagerInitFailed,
                Some(&e.to_string()),
            ));
        }
    };

    if let Err(e) = mgr.ensure_library_mode() {
        return Err(SnipError::sync_failure(
            crate::error::SyncFailureKind::LibraryModeInitFailed,
            Some(&e.to_string()),
        ));
    }

    let libraries_to_sync: Vec<_> = if let Some(name) = library_name {
        vec![name.to_string()]
    } else {
        // Enumerate from the config index, not the filesystem. An orphan
        // file left behind by a crash during delete_library (config saved
        // before file removal) must not be resurrected as a sync candidate.
        mgr.list_libraries()
            .iter()
            .map(|m| m.filename.clone())
            .collect()
    };

    if libraries_to_sync.is_empty() {
        tracing::warn!("No libraries to sync");
        return Err(SnipError::sync_failure(
            crate::error::SyncFailureKind::NoLibrariesToSync,
            None,
        ));
    }

    // Libraries that failed the server pre-flight below cannot sync, so they
    // must be reported as failures rather than silently dropped: a silent
    // `continue` left `status.failed` at zero, exited 0, cleared the pending
    // generation, and the library was never uploaded or retried.
    let mut preflight_failures: Vec<(String, String)> = Vec::new();

    for lib_name in &libraries_to_sync {
        let lib_path = mgr.get_libraries_dir().join(format!("{lib_name}.toml"));

        if !lib_path.exists() {
            tracing::warn!(library = %lib_name, "Library file not found, skipping");
            continue;
        }

        let (library_id, _last_sync, _last_sync_sequence, _sync_cursor_kind) =
            get_library_sync_info(&mut mgr, lib_name);

        if library_id.is_empty() {
            tracing::info!(library = %lib_name, "Creating library on server");
            let normalized_name = lib_name.to_lowercase().replace(' ', "-");

            match runtime.block_on(client.create_library(&normalized_name)) {
                Ok(server_lib) => {
                    let new_id = server_lib.id.clone();

                    if mgr.get_library_by_filename(lib_name).is_none()
                        && let Err(e) = mgr.add_existing_library(lib_name)
                    {
                        tracing::warn!(library = %lib_name, error = %e, "Failed to add library to config");
                    }

                    if let Err(e) = mgr.link_server_library(lib_name, &new_id) {
                        tracing::warn!(library = %lib_name, error = %e, "Failed to link library in config");
                        preflight_failures.push((
                            lib_name.clone(),
                            format!("Failed to link library to server: {e}"),
                        ));
                    }

                    tracing::info!(
                        library = %lib_name,
                        server_id = %new_id,
                        "Created and linked library to server"
                    );
                }
                Err(e) => {
                    tracing::error!(library = %lib_name, error = %e, "Failed to create library on server");
                    preflight_failures.push((
                        lib_name.clone(),
                        format!("Failed to create library on server: {e}"),
                    ));
                    continue;
                }
            }
        }
    }

    let total = libraries_to_sync.len();
    let mut completed = 0;
    let mut status = SyncStatus::new();
    let mut results: Vec<(String, bool, String)> = Vec::new();

    // Surface pre-flight failures before any library work starts.
    for (lib_name, message) in preflight_failures {
        status.failed += 1;
        results.push((lib_name, false, message));
    }

    let libraries_dir = mgr.get_libraries_dir().clone();
    let recovered = match check_and_complete_recovery_markers(
        &libraries_dir,
        &mut client,
        &mut mgr,
        runtime,
        &mut status,
        &mut results,
    ) {
        Ok(recovered) => recovered,
        Err(error) => {
            tracing::warn!(%error, "Recovery marker scan failed");
            HashSet::new()
        }
    };

    for lib_name in &libraries_to_sync {
        if recovered.contains(lib_name) {
            // Count it: the library is done, it just needed no upload work.
            // Skipping the increment left the final progress line short of
            // its own denominator (e.g. "[1/2]") whenever a library was
            // finished by the recovery-marker path.
            completed += 1;
            continue;
        }
        completed += 1;
        // Already reported as failed by the server pre-flight above; do not
        // count the same library twice.
        if results.iter().any(|(n, _, _)| n == lib_name) {
            tracing::warn!(library = %lib_name, "Skipping sync after failed server pre-flight");
            continue;
        }
        if std::io::stdout().is_terminal() {
            print!("\r[{completed}/{total}] Syncing {lib_name}...");
            std::io::Write::flush(&mut std::io::stdout()).ok();
        }

        let lib_path = mgr.get_libraries_dir().join(format!("{lib_name}.toml"));

        if !lib_path.exists() {
            tracing::warn!(library = %lib_name, "Library file not found, skipping sync");
            status.failed += 1;
            results.push((
                lib_name.clone(),
                false,
                "Library file not found".to_string(),
            ));
            continue;
        }

        let (library_id, last_sync, last_sync_sequence, sync_cursor_kind) =
            get_library_sync_info(&mut mgr, lib_name);

        if library_id.is_empty() {
            tracing::warn!(library = %lib_name, "Library not linked to server, skipping");
            status.failed += 1;
            results.push((
                lib_name.clone(),
                false,
                "Library not linked to server".to_string(),
            ));
            continue;
        }

        let snippets = match library::load_library(&lib_path) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(library = %lib_name, error = %e, "Failed to load library");
                status.failed += 1;
                results.push((lib_name.clone(), false, e.to_string()));
                continue;
            }
        };

        if direction == SyncDirection::Push || direction == SyncDirection::Bidirectional {
            let local_snippets: Vec<ProtoSnippet> =
                snippets.snippets.iter().map(to_proto_snippet).collect();

            if local_snippets.is_empty() && direction == SyncDirection::Push {
                tracing::info!(library = %lib_name, "No local changes to push, skipping");
                continue;
            }

            // The cursors this request carries depend on which cursor the
            // server is serving and on whether this sync pulls. A push-only
            // sync discards the server's rows, so it must not bootstrap (that
            // would download the whole library for nothing) and it must not
            // advance a sequence cursor.
            let client_cursor = ClientCursor {
                kind: sync_cursor_kind,
                sequence: (last_sync_sequence != 0).then_some(last_sync_sequence),
            };
            let pulls = direction != SyncDirection::Push;
            let cursors = request_cursors(client_cursor, last_sync, pulls);

            let result = runtime.block_on(client.sync_encrypted_with_cursors(
                local_snippets,
                cursors.timestamp,
                cursors.sequence,
                &library_id,
            ));

            match result {
                Ok(response) => {
                    if response.success {
                        let new_timestamp = response.server_timestamp;
                        // Captured before `response` is partially moved.
                        let server_sequence = response.server_sequence;

                        // Don't advance last_sync when encryption failures occurred,
                        // so failed snippets are retried on next sync.
                        let has_failures = response.skipped_count > 0;

                        if direction == SyncDirection::Push {
                            // The upload reached the server either way, so the
                            // library counts as pushed. Skipped records are a
                            // partial failure, not a merge conflict: counting
                            // them as conflicts reported an encryption or
                            // storage rejection as if two devices had raced.
                            //
                            // The sequence cursor is left untouched: this sync
                            // discarded the server's rows, so the watermark
                            // covers rows the client never received.
                            status.pushed += 1;
                            if !has_failures {
                                if let Err(e) = mgr.update_sync_cursors(
                                    lib_name,
                                    new_timestamp,
                                    sync_cursor_kind,
                                    SequenceCursor::Keep,
                                ) {
                                    tracing::warn!(library = %lib_name, error = %e, "Failed to update sync timestamp");
                                }
                            } else {
                                status.failed += 1;
                                results.push((
                                    lib_name.clone(),
                                    false,
                                    format!(
                                        "{} snippets skipped (will retry)",
                                        response.skipped_count
                                    ),
                                ));
                            }
                            continue;
                        }

                        let server_snippets = response.snippets;

                        match merge_and_save(&lib_path, lib_name, &server_snippets) {
                            Ok((_merged, _backup, conflicts)) => {
                                // The client merged the server's rows, so it
                                // holds everything the watermark covers and may
                                // adopt it.
                                let (new_kind, sequence_cursor) =
                                    apply_server_sequence(client_cursor, server_sequence, true);
                                if !has_failures
                                    && let Err(e) = mgr.update_sync_cursors(
                                        lib_name,
                                        new_timestamp,
                                        new_kind,
                                        sequence_cursor,
                                    )
                                {
                                    tracing::warn!(library = %lib_name, error = %e, "Failed to update sync timestamp");
                                }

                                status.add_pulled(server_snippets.len());

                                let mut notes = Vec::new();
                                if !conflicts.is_empty() {
                                    status.conflicts = status.conflicts.saturating_add(
                                        u32::try_from(conflicts.len()).unwrap_or(u32::MAX),
                                    );
                                    notes.push(format!(
                                        "{} snippets overwritten by another device",
                                        conflicts.len()
                                    ));
                                }
                                if has_failures {
                                    // Records were dropped: client-side
                                    // encryption failures, rows the server
                                    // refused to store, or payloads that failed
                                    // to decrypt. Reporting this library as
                                    // succeeded told the user it was in sync
                                    // while data was missing, and cleared the
                                    // pending generation so the dropped records
                                    // were never retried. Bidirectional is the
                                    // default direction, so this was the path
                                    // that mattered.
                                    status.failed += 1;
                                    notes.push(format!(
                                        "{} snippets skipped (will retry)",
                                        response.skipped_count
                                    ));
                                }
                                results.push((lib_name.clone(), !has_failures, notes.join("; ")));
                            }
                            Err(e) => {
                                status.failed += 1;
                                results.push((lib_name.clone(), false, e.to_string()));
                                continue;
                            }
                        }
                    } else {
                        status.failed += 1;
                        results.push((lib_name.clone(), false, response.message));
                    }
                }
                Err(e) => {
                    if matches!(
                        e,
                        SnipError::SyncFailure {
                            kind: crate::error::SyncFailureKind::LibraryNotFound,
                            ..
                        }
                    ) {
                        handle_library_not_found(
                            lib_name,
                            &lib_path,
                            &snippets,
                            &mut client,
                            &mut mgr,
                            runtime,
                            &mut status,
                            &mut results,
                        );
                    } else {
                        status.failed += 1;
                        results.push((lib_name.clone(), false, e.to_string()));
                    }
                }
            }
        }

        if direction == SyncDirection::Pull && !library_id.is_empty() {
            // A pull-only sync merges the server's rows, so it is the shape
            // that may adopt the server's watermark.
            let client_cursor = ClientCursor {
                kind: sync_cursor_kind,
                sequence: (last_sync_sequence != 0).then_some(last_sync_sequence),
            };
            let cursors = request_cursors(client_cursor, last_sync, true);

            let result = runtime.block_on(client.sync_encrypted_with_cursors(
                vec![],
                cursors.timestamp,
                cursors.sequence,
                &library_id,
            ));

            match result {
                Ok(response) => {
                    if response.success {
                        let new_timestamp = response.server_timestamp;
                        // Captured before `response` is partially moved.
                        let server_sequence = response.server_sequence;
                        let server_snippets = response.snippets;

                        match merge_and_save(&lib_path, lib_name, &server_snippets) {
                            Ok((_merged, _backup, conflicts)) => {
                                let has_failures = response.skipped_count > 0;
                                let (new_kind, sequence_cursor) =
                                    apply_server_sequence(client_cursor, server_sequence, true);
                                if !has_failures
                                    && let Err(e) = mgr.update_sync_cursors(
                                        lib_name,
                                        new_timestamp,
                                        new_kind,
                                        sequence_cursor,
                                    )
                                {
                                    tracing::warn!(library = %lib_name, error = %e, "Failed to update sync timestamp");
                                }
                                // Bidirectional sync uploads too, so the
                                // library counts as pushed here as well.
                                status.pushed += 1;
                                status.add_pulled(server_snippets.len());

                                let mut notes = Vec::new();
                                if !conflicts.is_empty() {
                                    status.conflicts = status.conflicts.saturating_add(
                                        u32::try_from(conflicts.len()).unwrap_or(u32::MAX),
                                    );
                                    notes.push(format!(
                                        "{} snippets overwritten by another device",
                                        conflicts.len()
                                    ));
                                }
                                if has_failures {
                                    // Records were dropped: client-side
                                    // encryption failures, rows the server
                                    // refused to store, or payloads that failed
                                    // to decrypt. Merging everything else and
                                    // exiting 0 told the user the library was in
                                    // sync while data was missing.
                                    status.failed += 1;
                                    notes.push(format!(
                                        "{} snippets skipped (will retry)",
                                        response.skipped_count
                                    ));
                                }
                                results.push((lib_name.clone(), !has_failures, notes.join("; ")));
                            }
                            Err(e) => {
                                status.failed += 1;
                                results.push((lib_name.clone(), false, e.to_string()));
                            }
                        }
                    } else {
                        status.failed += 1;
                        results.push((lib_name.clone(), false, response.message));
                    }
                }
                Err(e) => {
                    if matches!(
                        e,
                        SnipError::SyncFailure {
                            kind: crate::error::SyncFailureKind::LibraryNotFound,
                            ..
                        }
                    ) {
                        handle_library_not_found(
                            lib_name,
                            &lib_path,
                            &snippets,
                            &mut client,
                            &mut mgr,
                            runtime,
                            &mut status,
                            &mut results,
                        );
                    } else {
                        status.failed += 1;
                        results.push((lib_name.clone(), false, e.to_string()));
                    }
                }
            }
        }
    }

    for (name, _success, msg) in &results {
        if !msg.is_empty() {
            tracing::info!(library = %name, details = %msg, "Sync result");
        }
    }

    tracing::info!(
        pushed = status.pushed,
        pulled = status.pulled,
        conflicts = status.conflicts,
        failed = status.failed,
        "Sync complete"
    );

    if status.failed > 0 {
        Err(SnipError::sync_failure(
            crate::error::SyncFailureKind::PartialSyncFailure,
            None,
        ))
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VersionKey {
    updated_at: i64,
    device_id: String,
    fingerprint: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionWinner {
    Local,
    Remote,
    Equivalent,
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn fingerprint(
    id: &str,
    description: &str,
    command: &str,
    tags: &[String],
    created_at: i64,
    updated_at: i64,
    device_id: &str,
    deleted: bool,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, id);
    hash_field(&mut hasher, description);
    hash_field(&mut hasher, command);
    hasher.update((tags.len() as u64).to_le_bytes());
    for tag in tags {
        hash_field(&mut hasher, tag);
    }
    hasher.update(created_at.to_le_bytes());
    hasher.update(updated_at.to_le_bytes());
    hash_field(&mut hasher, device_id);
    hasher.update([deleted as u8]);
    hasher.finalize().into()
}

fn local_version_key(snippet: &Snippet) -> VersionKey {
    VersionKey {
        updated_at: snippet.updated_at,
        device_id: snippet.device_id.clone(),
        fingerprint: fingerprint(
            &snippet.id,
            &snippet.description,
            &snippet.command,
            &snippet.tags,
            snippet.created_at,
            snippet.updated_at,
            &snippet.device_id,
            snippet.deleted,
        ),
    }
}

fn remote_version_key(snippet: &ProtoSnippet) -> VersionKey {
    VersionKey {
        updated_at: snippet.updated_at,
        device_id: snippet.device_id.clone(),
        fingerprint: fingerprint(
            &snippet.id,
            &snippet.description,
            &snippet.command,
            &snippet.tags,
            snippet.created_at,
            snippet.updated_at,
            &snippet.device_id,
            snippet.deleted,
        ),
    }
}

fn choose_version(local: &Snippet, remote: &ProtoSnippet) -> VersionWinner {
    // This product intentionally has no resurrection: an explicit deletion
    // wins even when the other copy has a later wall-clock timestamp.
    match (local.deleted, remote.deleted) {
        (true, false) => VersionWinner::Local,
        (false, true) => VersionWinner::Remote,
        (true, true) => VersionWinner::Equivalent,
        // Timestamp-first ordering resolves the common case without hashing:
        // `VersionKey` orders as `(updated_at, device_id, fingerprint)`, so
        // compare the first two fields directly and compute the SHA-256
        // fingerprint lazily only on a full tie.
        (false, false) => match local.updated_at.cmp(&remote.updated_at) {
            Ordering::Less => VersionWinner::Remote,
            Ordering::Greater => VersionWinner::Local,
            Ordering::Equal => match local.device_id.cmp(&remote.device_id) {
                Ordering::Less => VersionWinner::Remote,
                Ordering::Greater => VersionWinner::Local,
                Ordering::Equal => {
                    match local_version_key(local).cmp(&remote_version_key(remote)) {
                        Ordering::Less => VersionWinner::Remote,
                        Ordering::Greater => VersionWinner::Local,
                        Ordering::Equal => VersionWinner::Equivalent,
                    }
                }
            },
        },
    }
}

/// Ids whose server copy actually won the merge, i.e. genuine overwrites.
///
/// These are the only records that deserve the "N snippets overwritten by
/// another device" note and a `status.conflicts` increment. A server row with
/// a foreign `device_id` is not enough: `choose_version` still resolves ties
/// by timestamp, device id, and fingerprint, so a stale or byte-identical
/// remote copy leaves the local version in place.
fn overwritten_by_remote(local: &Snippets, server_snippets: &[ProtoSnippet]) -> Vec<String> {
    let local_by_id: std::collections::HashMap<_, _> =
        local.snippets.iter().map(|s| (&s.id, s)).collect();

    server_snippets
        .iter()
        .filter_map(|server_snip| {
            // A remote tombstone is a deletion, not an overwrite: the merge
            // keeps the record deleted, so nothing was replaced by another
            // device. `choose_version` reports `Remote` for
            // `(local live, remote deleted)`, so the tombstone has to be
            // excluded here or every remote deletion is counted as a
            // conflict.
            if server_snip.deleted {
                return None;
            }
            let local_snip = local_by_id.get(&server_snip.id)?;
            matches!(
                choose_version(local_snip, server_snip),
                VersionWinner::Remote
            )
            .then(|| server_snip.id.clone())
        })
        .collect()
}

fn merge_snippets(local: &Snippets, server_snippets: &[ProtoSnippet]) -> Snippets {
    let local_by_id: std::collections::HashMap<_, _> =
        local.snippets.iter().map(|s| (s.id.clone(), s)).collect();

    let mut merged_snippets: Vec<Snippet> = Vec::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for server_snip in server_snippets {
        seen_ids.insert(server_snip.id.clone());

        if let Some(local_snip) = local_by_id.get(&server_snip.id) {
            match choose_version(local_snip, server_snip) {
                VersionWinner::Remote if server_snip.deleted => merged_snippets.push(Snippet {
                    id: local_snip.id.clone(),
                    description: local_snip.description.clone(),
                    command: local_snip.command.clone(),
                    output: local_snip.output.clone(),
                    tags: local_snip.tags.clone(),
                    folders: local_snip.folders.clone(),
                    favorite: local_snip.favorite,
                    created_at: local_snip.created_at,
                    // `choose_version` returns `Remote` for `(false, true)`
                    // *without* comparing timestamps — deletion wins outright.
                    // Taking `server_snip.updated_at` verbatim would therefore
                    // lower the local timestamp whenever the tombstone is
                    // older, regressing the record below a watermark other
                    // clients already synced past. Mirrors the local-tombstone
                    // arm below. No resurrection is implied: the record is
                    // still marked deleted.
                    updated_at: local_snip.updated_at.max(server_snip.updated_at),
                    device_id: local_snip.device_id.clone(),
                    deleted: true,
                }),
                VersionWinner::Remote => merged_snippets.push(Snippet {
                    id: server_snip.id.clone(),
                    description: server_snip.description.clone(),
                    command: server_snip.command.clone(),
                    output: local_snip.output.clone(),
                    tags: server_snip.tags.clone(),
                    folders: local_snip.folders.clone(),
                    favorite: local_snip.favorite,
                    created_at: local_snip.created_at.min(server_snip.created_at),
                    updated_at: server_snip.updated_at,
                    device_id: server_snip.device_id.clone(),
                    deleted: false,
                }),
                VersionWinner::Local if local_snip.deleted => merged_snippets.push(Snippet {
                    id: local_snip.id.clone(),
                    description: local_snip.description.clone(),
                    command: local_snip.command.clone(),
                    output: local_snip.output.clone(),
                    tags: local_snip.tags.clone(),
                    folders: local_snip.folders.clone(),
                    favorite: local_snip.favorite,
                    created_at: local_snip.created_at,
                    updated_at: local_snip.updated_at.max(server_snip.updated_at),
                    device_id: local_snip.device_id.clone(),
                    deleted: true,
                }),
                VersionWinner::Local => merged_snippets.push((*local_snip).clone()),
                VersionWinner::Equivalent if local_snip.deleted => continue,
                VersionWinner::Equivalent => merged_snippets.push((*local_snip).clone()),
            }
        } else {
            // A server-only tombstone is intentionally dropped: the local
            // device never observed this snippet and therefore cannot have a
            // local deletion to preserve. This is the no-resurrection policy
            // for deletions that were never synced to this device.
            if server_snip.deleted {
                continue;
            }
            merged_snippets.push(Snippet {
                id: server_snip.id.clone(),
                description: server_snip.description.clone(),
                command: server_snip.command.clone(),
                output: String::new(),
                tags: server_snip.tags.clone(),
                folders: Vec::new(),
                favorite: false,
                created_at: server_snip.created_at,
                updated_at: server_snip.updated_at,
                device_id: server_snip.device_id.clone(),
                deleted: false,
            });
        }
    }

    for local_snip in &local.snippets {
        if seen_ids.contains(&local_snip.id) {
            continue;
        }
        // A live snippet absent from the server response was simply never
        // uploaded; keep it.
        //
        // A *tombstone* absent from the server response is a deletion the
        // server has not acknowledged yet. The response is a delta (the
        // server's cursor filter is inclusive), so a tombstone is missing
        // whenever the server row sits below the `last_sync` watermark — guaranteed in
        // pull-only mode, where nothing is uploaded at all. Dropping it
        // here erased the record of the intent: the deletion could never be
        // propagated, and the server's live copy would resurrect on the next
        // sync that did cross the watermark. Retain it so the tombstone is
        // re-uploaded until the server acknowledges it (at which point the id
        // appears in `seen_ids` and the `Equivalent if local_snip.deleted`
        // arm above retires the record).
        merged_snippets.push(local_snip.clone());
    }

    // `sort_by_cached_key` computes each snippet's version key once (O(n)
    // hashes). The previous `sort_by_key` closure re-ran the full SHA-256
    // fingerprint on every comparison (O(n log n) hashes per sync).
    // `(Reverse(updated_at), Reverse(key))` collapses to `Reverse(key)`
    // because `updated_at` is the key's first field.
    merged_snippets.sort_by_cached_key(|b| {
        (
            std::cmp::Reverse(b.updated_at),
            std::cmp::Reverse(local_version_key(b)),
        )
    });

    Snippets {
        snippets: merged_snippets,
        folders: local.folders.clone(),
    }
}

/// Runs a sync with the default settings (bidirectional, all libraries).
pub fn run_default_sync(runtime: &tokio::runtime::Runtime) -> SnipResult<()> {
    let settings = crate::config::load_sync_settings()?;
    run_sync(&settings, None, false, false, runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LibraryConfig, LibraryMeta, Snippet, Snippets};
    use crate::proto::Snippet as ProtoSnippet;

    /// A manager over a throwaway config directory.
    fn test_manager() -> (tempfile::TempDir, library::LibraryManager) {
        let temp = tempfile::tempdir().expect("test helper: temp dir");
        let config_dir = temp.path().to_path_buf();
        let manager = library::LibraryManager {
            config_dir: config_dir.clone(),
            libraries_dir: config_dir.join("libraries"),
            premade_dir: config_dir.join("premade"),
            config: LibraryConfig {
                libraries: vec![LibraryMeta {
                    filename: "work".to_string(),
                    library_id: "lib-id".to_string(),
                    is_primary: true,
                    last_sync: None,
                    last_sync_sequence: None,
                    sync_cursor_kind: SyncCursorKind::Unknown,
                    server_id: None,
                }],
                generation: 0,
            },
        };
        (temp, manager)
    }

    /// A response that carries no sequence leaves the stored sequence cursor
    /// untouched: the client keeps using the timestamp cursor, which is the
    /// path taken against a server that does not serve the sequence.
    #[test]
    fn test_a_zero_valued_response_sequence_leaves_the_sequence_cursor_unchanged() {
        let (_temp, mut mgr) = test_manager();

        mgr.update_sync_cursors(
            "work",
            42,
            SyncCursorKind::Sequence,
            SequenceCursor::Advance(7),
        )
        .unwrap();
        assert_eq!(mgr.last_sync_sequence("work"), Some(7));

        // A sequence-path client that gets no sequence back has fallen off
        // the sequence path: the stored cursor is dropped, not kept.
        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Sequence,
                sequence: Some(7),
            },
            0,
            true,
        );
        assert_eq!(kind, SyncCursorKind::Timestamp);
        assert_eq!(cursor, SequenceCursor::Reset);
        mgr.update_sync_cursors("work", 43, kind, cursor).unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), None);
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Timestamp);
        assert_eq!(
            mgr.get_library_by_filename("work").unwrap().last_sync,
            Some(43)
        );
    }

    /// A response that carries a sequence advances the stored sequence cursor.
    #[test]
    fn test_a_non_zero_response_sequence_advances_the_sequence_cursor() {
        let (_temp, mut mgr) = test_manager();

        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Sequence,
                sequence: Some(7),
            },
            9,
            true,
        );
        assert_eq!(kind, SyncCursorKind::Sequence);
        assert_eq!(cursor, SequenceCursor::Advance(9));
        mgr.update_sync_cursors("work", 42, kind, cursor).unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), Some(9));
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Sequence);
    }

    /// The bootstrap: an unknown cursor kind plus a server that answers a
    /// sequence moves the client onto the sequence path.
    #[test]
    fn test_the_bootstrap_adopts_the_server_sequence() {
        let (_temp, mut mgr) = test_manager();

        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Unknown);

        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Unknown,
                sequence: None,
            },
            5,
            true,
        );
        assert_eq!(kind, SyncCursorKind::Sequence);
        assert_eq!(cursor, SequenceCursor::Advance(5));
        mgr.update_sync_cursors("work", 42, kind, cursor).unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), Some(5));
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Sequence);
    }

    /// A bootstrap against a server that does not serve a sequence leaves the
    /// client on the timestamp path and does not repeat the bootstrap.
    #[test]
    fn test_the_bootstrap_against_a_timestamp_only_server_stays_on_the_timestamp_path() {
        let (_temp, mut mgr) = test_manager();

        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Unknown,
                sequence: None,
            },
            0,
            true,
        );
        assert_eq!(kind, SyncCursorKind::Timestamp);
        assert_eq!(cursor, SequenceCursor::Keep);
        mgr.update_sync_cursors("work", 42, kind, cursor).unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), None);
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Timestamp);
    }

    /// A push-only sync discards the server's rows, so it must not adopt or
    /// advance a sequence cursor: the watermark covers rows the client never
    /// received.
    #[test]
    fn test_a_push_only_sync_never_adopts_or_advances_the_sequence_cursor() {
        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Unknown,
                sequence: None,
            },
            5,
            false,
        );
        assert_eq!(kind, SyncCursorKind::Unknown);
        assert_eq!(cursor, SequenceCursor::Keep);

        let (kind, cursor) = apply_server_sequence(
            ClientCursor {
                kind: SyncCursorKind::Sequence,
                sequence: Some(7),
            },
            9,
            false,
        );
        assert_eq!(kind, SyncCursorKind::Sequence);
        assert_eq!(cursor, SequenceCursor::Keep);
    }

    /// The request shape follows the recorded cursor kind: an unknown kind
    /// bootstraps with a full sync, the sequence kind sends the stored
    /// cursor, and the timestamp kind sends the timestamp delta.
    #[test]
    fn test_the_request_shape_follows_the_recorded_cursor_kind() {
        let unknown = ClientCursor {
            kind: SyncCursorKind::Unknown,
            sequence: None,
        };
        let bootstrap = request_cursors(unknown, 42, true);
        assert_eq!(bootstrap.timestamp, 0);
        assert_eq!(bootstrap.sequence, 0);

        // A push-only sync must not bootstrap: it would download the whole
        // library for rows the client discards.
        let push_only = request_cursors(unknown, 42, false);
        assert_eq!(push_only.timestamp, 42);
        assert_eq!(push_only.sequence, 0);

        let sequence = ClientCursor {
            kind: SyncCursorKind::Sequence,
            sequence: Some(7),
        };
        let delta = request_cursors(sequence, 42, true);
        assert_eq!(delta.timestamp, 42);
        assert_eq!(delta.sequence, 7);

        let timestamp = ClientCursor {
            kind: SyncCursorKind::Timestamp,
            sequence: None,
        };
        let delta = request_cursors(timestamp, 42, true);
        assert_eq!(delta.timestamp, 42);
        assert_eq!(delta.sequence, 0);
    }

    /// A re-created server library starts its sequence space from scratch, so
    /// the stored cursor is cleared instead of advanced.
    #[test]
    fn test_the_sequence_cursor_is_cleared_for_a_recreated_library() {
        let (_temp, mut mgr) = test_manager();

        mgr.update_sync_cursors(
            "work",
            42,
            SyncCursorKind::Sequence,
            SequenceCursor::Advance(7),
        )
        .unwrap();
        mgr.update_sync_cursors("work", 43, SyncCursorKind::Unknown, SequenceCursor::Reset)
            .unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), None);
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Unknown);
    }

    /// A relink points the library at a different server-side library, so the
    /// stored sequence cursor no longer applies and the recorded cursor kind
    /// returns to unknown.
    #[test]
    fn test_a_relink_clears_the_sequence_cursor_and_the_cursor_kind() {
        let (_temp, mut mgr) = test_manager();

        mgr.update_sync_cursors(
            "work",
            42,
            SyncCursorKind::Sequence,
            SequenceCursor::Advance(7),
        )
        .unwrap();
        mgr.relink_server_library("work", "server-id-2", Some(0))
            .unwrap();

        assert_eq!(mgr.last_sync_sequence("work"), None);
        assert_eq!(mgr.sync_cursor_kind("work"), SyncCursorKind::Unknown);
    }

    fn make_local_snippet(id: &str, desc: &str, cmd: &str, updated_at: i64) -> Snippet {
        Snippet {
            id: id.to_string(),
            description: desc.to_string(),
            command: cmd.to_string(),
            tags: vec!["local".to_string()],
            folders: vec!["work".to_string()],
            output: "cached".to_string(),
            favorite: true,
            created_at: 100,
            updated_at,
            device_id: "device-1".to_string(),
            deleted: false,
        }
    }

    fn make_server_snippet(id: &str, desc: &str, cmd: &str, updated_at: i64) -> ProtoSnippet {
        ProtoSnippet {
            id: id.to_string(),
            description: desc.to_string(),
            command: cmd.to_string(),
            tags: vec!["server".to_string()],
            created_at: 100,
            updated_at,
            device_id: "device-2".to_string(),
            deleted: false,
            encrypted: false,
        }
    }

    fn as_proto(snippet: &Snippet) -> ProtoSnippet {
        to_proto_snippet(snippet)
    }

    fn as_snippet(snippet: &ProtoSnippet) -> Snippet {
        Snippet {
            id: snippet.id.clone(),
            description: snippet.description.clone(),
            command: snippet.command.clone(),
            output: String::new(),
            tags: snippet.tags.clone(),
            folders: Vec::new(),
            favorite: false,
            created_at: snippet.created_at,
            updated_at: snippet.updated_at,
            device_id: snippet.device_id.clone(),
            deleted: snippet.deleted,
        }
    }

    fn merged_description(local: &Snippet, remote: &ProtoSnippet) -> String {
        merge_snippets(
            &Snippets {
                snippets: vec![local.clone()],
                folders: Vec::new(),
            },
            std::slice::from_ref(remote),
        )
        .snippets
        .first()
        .map(|snippet| snippet.description.clone())
        .unwrap_or_default()
    }

    #[test]
    fn test_server_wins_with_newer_timestamp() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local desc", "local cmd", 100)],
            folders: vec![],
        };
        let server = vec![make_server_snippet("1", "server desc", "server cmd", 200)];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        assert_eq!(merged.snippets[0].description, "server desc");
        assert_eq!(merged.snippets[0].command, "server cmd");
        assert_eq!(merged.snippets[0].updated_at, 200);
        // Local-only fields preserved
        assert_eq!(merged.snippets[0].output, "cached");
        assert_eq!(merged.snippets[0].folders, vec!["work"]);
        assert!(merged.snippets[0].favorite);
    }

    #[test]
    fn test_local_wins_with_newer_timestamp() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local desc", "local cmd", 300)],
            folders: vec![],
        };
        let server = vec![make_server_snippet("1", "server desc", "server cmd", 200)];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        assert_eq!(merged.snippets[0].description, "local desc");
        assert_eq!(merged.snippets[0].command, "local cmd");
    }

    #[test]
    fn test_equal_timestamp_different_devices_is_role_independent() {
        let mut a = make_local_snippet("1", "A", "echo A", 100);
        a.device_id = "device-a".to_string();
        let mut b = make_server_snippet("1", "B", "echo B", 100);
        b.device_id = "device-b".to_string();

        let forward = merged_description(&a, &b);
        let reverse = merged_description(&as_snippet(&b), &as_proto(&a));
        assert_eq!(forward, reverse);
        assert!(matches!(
            choose_version(&a, &b),
            VersionWinner::Local | VersionWinner::Remote
        ));
    }

    #[test]
    fn test_equal_timestamp_same_device_uses_content_fingerprint() {
        let mut a = make_local_snippet("1", "A", "echo A", 100);
        a.device_id = "same-device".to_string();
        let mut b = make_server_snippet("1", "B", "echo B", 100);
        b.device_id = "same-device".to_string();

        let forward = merged_description(&a, &b);
        let reverse = merged_description(&as_snippet(&b), &as_proto(&a));
        assert_eq!(forward, reverse);
        assert_ne!(forward, "");
    }

    #[test]
    fn test_equal_timestamp_delete_live_is_role_independent() {
        let mut deleted = make_local_snippet("1", "deleted", "echo deleted", 100);
        deleted.deleted = true;
        let live = make_server_snippet("1", "live", "echo live", 100);

        let forward = merge_snippets(
            &Snippets {
                snippets: vec![deleted.clone()],
                folders: Vec::new(),
            },
            std::slice::from_ref(&live),
        );
        let reverse = merge_snippets(
            &Snippets {
                snippets: vec![as_snippet(&live)],
                folders: Vec::new(),
            },
            &[as_proto(&deleted)],
        );
        assert_eq!(forward.snippets[0].deleted, reverse.snippets[0].deleted);
        assert!(forward.snippets[0].deleted);
        assert!(reverse.snippets[0].deleted);
    }

    #[test]
    fn test_recovery_marker_is_atomic_and_corrupt_marker_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = recovery_marker_path(dir.path(), "work");
        let marker = SyncRecoveryMarker {
            schema: 1,
            local_library_name: "work".to_string(),
            local_library_id: "local-id".to_string(),
            server_library_id: Some("server-id".to_string()),
            created_at_unix_ms: 1,
            phase: RecoveryPhase::RemoteCreated,
        };
        write_recovery_marker(&path, &marker).unwrap();
        assert_eq!(read_recovery_marker(&path).unwrap(), marker);

        fs::write(&path, "not valid toml = [").unwrap();
        assert!(read_recovery_marker(&path).is_err());
        assert!(path.exists());
    }

    #[test]
    fn test_new_server_snippet_added() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 100)],
            folders: vec![],
        };
        let server = vec![
            make_server_snippet("1", "local", "echo 1", 100),
            make_server_snippet("2", "new server", "echo 2", 150),
        ];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 2);
        let ids: Vec<&str> = merged.snippets.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"1"));
        assert!(ids.contains(&"2"));
    }

    #[test]
    fn test_older_server_tombstone_does_not_regress_local_updated_at() {
        // `choose_version` returns `Remote` for (live, deleted) without
        // comparing timestamps, so an older tombstone must not lower the local
        // `updated_at` — doing so regresses the record below a watermark other
        // clients already synced past. Deletion still wins (no resurrection).
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 500)],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "deleted".to_string(),
            command: "echo deleted".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "d".to_string(),
            deleted: true,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        assert!(
            merged.snippets[0].deleted,
            "deletion must still win regardless of timestamp"
        );
        assert_eq!(
            merged.snippets[0].updated_at, 500,
            "older tombstone must not regress the local updated_at"
        );
        assert_eq!(merged.snippets[0].description, "local");
        assert_eq!(merged.snippets[0].command, "echo 1");
    }

    #[test]
    fn test_newer_server_tombstone_still_adopts_its_timestamp() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 100)],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "deleted".to_string(),
            command: "echo deleted".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "d".to_string(),
            deleted: true,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets[0].updated_at, 200);
    }

    #[test]
    fn test_deleted_server_snippet_excluded() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 100)],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "deleted".to_string(),
            command: "echo deleted".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "d".to_string(),
            deleted: true,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        // Server-deleted snippet with existing local copy: local marked deleted, data preserved
        assert_eq!(merged.snippets.len(), 1);
        assert!(merged.snippets[0].deleted);
        assert_eq!(merged.snippets[0].description, "local");
        assert_eq!(merged.snippets[0].command, "echo 1");
    }

    #[test]
    fn test_server_delete_local_already_deleted_excluded() {
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "deleted locally".to_string(),
                command: "echo 1".to_string(),
                tags: vec![],
                folders: vec![],
                output: String::new(),
                favorite: false,
                created_at: 100,
                updated_at: 100,
                device_id: "d".to_string(),
                deleted: true,
            }],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "deleted".to_string(),
            command: "echo deleted".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "d".to_string(),
            deleted: true,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        // Both agree deleted: excluded entirely
        assert_eq!(merged.snippets.len(), 0);
    }

    #[test]
    fn test_local_only_snippet_preserved() {
        let local = Snippets {
            snippets: vec![
                make_local_snippet("1", "local 1", "echo 1", 100),
                make_local_snippet("2", "local 2", "echo 2", 100),
            ],
            folders: vec![],
        };
        let server = vec![make_server_snippet("1", "server 1", "echo 1", 100)];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 2);
        assert!(merged.snippets.iter().any(|s| s.id == "2"));
    }

    #[test]
    fn test_overwritten_by_remote_requires_remote_to_win() {
        // A foreign device_id alone is not an overwrite. Here the local copy
        // is newer, so the local version survives and nothing is reported.
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 500)],
            folders: vec![],
        };
        let server = vec![make_server_snippet("1", "server", "echo 1", 100)];

        assert!(overwritten_by_remote(&local, &server).is_empty());
    }

    #[test]
    fn test_overwritten_by_remote_reports_genuine_overwrite() {
        // Same foreign device, but the server copy is newer, so it wins.
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 100)],
            folders: vec![],
        };
        let server = vec![make_server_snippet("1", "server", "echo 1", 900)];

        assert_eq!(
            overwritten_by_remote(&local, &server),
            vec!["1".to_string()]
        );
    }

    #[test]
    fn test_overwritten_by_remote_ignores_identical_content() {
        // Byte-identical copies resolve to `Equivalent`, not an overwrite, so
        // a read-only device no longer reports phantom overwrites.
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "same".to_string(),
                command: "echo same".to_string(),
                tags: vec![],
                folders: vec![],
                output: String::new(),
                favorite: false,
                created_at: 100,
                updated_at: 200,
                device_id: "shared".to_string(),
                deleted: false,
            }],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "same".to_string(),
            command: "echo same".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "shared".to_string(),
            deleted: false,
            encrypted: false,
        }];

        assert!(overwritten_by_remote(&local, &server).is_empty());
    }

    #[test]
    fn test_overwritten_by_remote_skips_server_only_records() {
        // No local counterpart: nothing was overwritten, it was downloaded.
        let local = Snippets {
            snippets: vec![],
            folders: vec![],
        };
        let server = vec![make_server_snippet("9", "new", "echo 9", 900)];

        assert!(overwritten_by_remote(&local, &server).is_empty());
    }

    #[test]
    fn test_overwritten_by_remote_excludes_remote_tombstone() {
        // A remote deletion wins the merge (no resurrection), but nothing was
        // overwritten: the tombstone must not be reported as a conflict.
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 500)],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            deleted: true,
            ..make_server_snippet("1", "local", "echo 1", 200)
        }];

        assert!(overwritten_by_remote(&local, &server).is_empty());
    }

    #[test]
    fn test_unacknowledged_local_tombstone_is_preserved() {
        // The server response is a delta, so a local tombstone can be absent
        // even though the server has not yet seen the deletion. Retaining it
        // is what allows the deletion to be retried; erasing it lost the
        // intent permanently and let the server's copy resurrect.
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "deleted locally".to_string(),
                command: "echo 1".to_string(),
                tags: vec![],
                folders: vec![],
                output: String::new(),
                favorite: false,
                created_at: 100,
                updated_at: 100,
                device_id: "d".to_string(),
                deleted: true,
            }],
            folders: vec![],
        };
        let server = vec![];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        assert!(merged.snippets[0].deleted);
        assert_eq!(merged.snippets[0].id, "1");
    }

    #[test]
    fn test_acknowledged_local_tombstone_is_retired() {
        // Once the server echoes the tombstone back the id lands in
        // `seen_ids`, both sides agree it is deleted, and the record can be
        // dropped without losing the intent (the server holds it).
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "deleted locally".to_string(),
                command: "echo 1".to_string(),
                tags: vec![],
                folders: vec![],
                output: String::new(),
                favorite: false,
                created_at: 100,
                updated_at: 100,
                device_id: "d".to_string(),
                deleted: true,
            }],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            deleted: true,
            ..make_server_snippet("1", "deleted locally", "echo 1", 100)
        }];

        let merged = merge_snippets(&local, &server);
        assert!(merged.snippets.is_empty());
    }

    #[test]
    fn test_merge_preserves_folders() {
        let local = Snippets {
            snippets: vec![make_local_snippet("1", "local", "echo 1", 100)],
            folders: vec!["work".to_string(), "personal".to_string()],
        };
        let server = vec![];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.folders, vec!["work", "personal"]);
    }

    #[test]
    fn test_merge_sorted_by_updated_at_descending() {
        let local = Snippets {
            snippets: vec![
                make_local_snippet("1", "old", "echo 1", 100),
                make_local_snippet("2", "mid", "echo 2", 200),
            ],
            folders: vec![],
        };
        let server = vec![make_server_snippet("3", "new", "echo 3", 300)];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 3);
        assert_eq!(merged.snippets[0].updated_at, 300);
        assert_eq!(merged.snippets[1].updated_at, 200);
        assert_eq!(merged.snippets[2].updated_at, 100);
    }

    #[test]
    fn test_local_deleted_not_resurrected_by_newer_server() {
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "deleted locally".to_string(),
                command: "echo 1".to_string(),
                tags: vec![],
                folders: vec![],
                output: String::new(),
                favorite: false,
                created_at: 100,
                updated_at: 100,
                device_id: "d".to_string(),
                deleted: true,
            }],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "server version".to_string(),
            command: "echo server".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200,
            device_id: "d".to_string(),
            deleted: false,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        assert!(
            merged.snippets[0].deleted,
            "locally deleted snippet should stay deleted even when server has a newer non-deleted copy"
        );
        assert_eq!(merged.snippets[0].updated_at, 200);
    }

    #[test]
    fn test_proto_snippet_excludes_usage_metadata() {
        // Verify that converting library::Snippet to ProtoSnippet does not
        // carry over local-only fields (output, folders, favorite).  Usage
        // data (use_count, last_used_at) lives in a separate file
        // (usage.toml) and is never loaded during sync, so there is no
        // field on library::Snippet to carry.  This test is a regression
        // guard: if someone adds usage fields to the proto schema, this
        // test ensures they are not silently included in sync payloads.
        let local = Snippet {
            id: "test-id".to_string(),
            description: "desc".to_string(),
            command: "echo hello".to_string(),
            tags: vec!["tag".to_string()],
            folders: vec!["folder".to_string()],
            output: "cached output".to_string(),
            favorite: true,
            created_at: 1000,
            updated_at: 2000,
            device_id: "device-1".to_string(),
            deleted: false,
        };

        let proto: ProtoSnippet = to_proto_snippet(&local);

        // ProtoSnippet should carry sync-relevant fields
        assert_eq!(proto.id, "test-id");
        assert_eq!(proto.description, "desc");
        assert_eq!(proto.command, "echo hello");
        assert_eq!(proto.tags, vec!["tag".to_string()]);
        assert_eq!(proto.created_at, 1000);
        assert_eq!(proto.updated_at, 2000);
        assert_eq!(proto.device_id, "device-1");

        // ProtoSnippet (prost-generated) intentionally does NOT have these
        // fields: output, folders, favorite, use_count, last_used_at.
        // The compiler enforces their absence — any attempt to access a
        // nonexistent field is a compile error.  This test documents that
        // contract and serves as a regression guard for future changes.
        //
        // If you need to add a field to ProtoSnippet, ensure it is not
        // local-only usage metadata before adding it here.
    }

    #[test]
    fn test_merge_preserves_local_output_when_server_wins() {
        let local = Snippets {
            snippets: vec![Snippet {
                id: "1".to_string(),
                description: "local desc".to_string(),
                command: "echo local".to_string(),
                tags: vec![],
                folders: vec![],
                output: "local output metadata".to_string(),
                favorite: false,
                created_at: 100,
                updated_at: 100,
                device_id: "d".to_string(),
                deleted: false,
            }],
            folders: vec![],
        };
        let server = vec![ProtoSnippet {
            id: "1".to_string(),
            description: "server desc".to_string(),
            command: "echo server".to_string(),
            tags: vec![],
            created_at: 100,
            updated_at: 200, // server is newer
            device_id: "d".to_string(),
            deleted: false,
            encrypted: false,
        }];

        let merged = merge_snippets(&local, &server);
        assert_eq!(merged.snippets.len(), 1);
        // Server wins on description/command (newer timestamp)
        assert_eq!(merged.snippets[0].description, "server desc");
        assert_eq!(merged.snippets[0].command, "echo server");
        // But local output is preserved (it's a local-only field)
        assert_eq!(merged.snippets[0].output, "local output metadata");
    }
}
