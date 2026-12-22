//! **Layer: Application**
//!
//! `snp repair` command — conservative, backed-up, idempotent repair.
//!
//! Validates configuration and library files, identifies safe repair
//! candidates, and applies fixes only when explicitly requested.
//! Always creates a backup before any mutations.

use crate::diagnostics::{
    DiagnosticCode, DiagnosticRepairability, DiagnosticSeverity, diagnostic_code,
};
use crate::error::{SnipError, SnipResult};
use crate::library::LibraryManager;
use std::fs;
use std::path::{Path, PathBuf};

/// Canonical Clap arguments for `snp repair` and `snp data repair`.
///
/// Single source of truth for both spellings. Top-level uses
/// `alias = "rp"`; the `data` spelling has no alias.
#[derive(Debug, Clone, clap::Args)]
pub struct RepairArgs {
    /// Show planned repairs without making changes
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub dry_run: bool,
    /// Apply safe repairs (creates backup first)
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub apply: bool,
    /// Repair a specific library
    #[arg(short, long)]
    pub library: Option<String>,
    /// Output as JSON
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub json: bool,
}

/// Typed repair action categories for safe, structured repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairAction {
    /// Prune orphaned usage entries (usage index entries for snippets that no longer exist).
    PruneOrphanedUsage,
    /// Roll back an interrupted transaction (Prepared, Committing, RollingBack).
    RollbackTransaction {
        /// Transaction ID to roll back.
        transaction_id: String,
    },
    /// Resume cleanup for a CleaningUp transaction.
    ResumeCleanup {
        /// Transaction ID to resume cleanup for.
        transaction_id: String,
    },
    /// Finalize a CommittedLocal transaction (complete pending, then cleanup).
    FinalizeCommittedLocal {
        /// Transaction ID to finalize.
        transaction_id: String,
    },
    /// Clean up a legacy Committed journal with artifacts.
    CleanupLegacyCommitted {
        /// Transaction ID.
        transaction_id: String,
    },
    /// Clean up a legacy RolledBack journal with artifacts.
    CleanupLegacyRolledBack {
        /// Transaction ID.
        transaction_id: String,
    },
    /// Remove a terminal journal with no artifacts.
    RemoveTerminalJournal {
        /// Transaction ID.
        transaction_id: String,
    },
    /// Remove an orphaned transaction artifact directory (no matching journal).
    RemoveOrphanedArtifact,
    /// Repair library index (duplicate entries, missing primary, etc.).
    RepairLibraryIndex,
    /// Repair snippet IDs (duplicates, missing IDs).
    RepairSnippetIds,
    /// Repair timestamps (missing, invalid).
    RepairTimestamps,
}

impl RepairAction {
    /// Per-action category label (distinct from per-finding `RepairItem::category`).
    pub fn action_category(&self) -> &'static str {
        match self {
            RepairAction::PruneOrphanedUsage => "usage",
            RepairAction::RollbackTransaction { .. } => "transaction",
            RepairAction::ResumeCleanup { .. } => "transaction",
            RepairAction::FinalizeCommittedLocal { .. } => "transaction",
            RepairAction::CleanupLegacyCommitted { .. } => "transaction",
            RepairAction::CleanupLegacyRolledBack { .. } => "transaction",
            RepairAction::RemoveTerminalJournal { .. } => "transaction",
            RepairAction::RemoveOrphanedArtifact => "transaction",
            RepairAction::RepairLibraryIndex => "index",
            RepairAction::RepairSnippetIds => "ids",
            RepairAction::RepairTimestamps => "timestamps",
        }
    }

    /// Whether this action is safe to apply automatically.
    pub fn is_safe(&self) -> bool {
        matches!(
            self,
            RepairAction::PruneOrphanedUsage
                | RepairAction::RollbackTransaction { .. }
                | RepairAction::ResumeCleanup { .. }
                | RepairAction::FinalizeCommittedLocal { .. }
                | RepairAction::CleanupLegacyCommitted { .. }
                | RepairAction::CleanupLegacyRolledBack { .. }
                | RepairAction::RemoveTerminalJournal { .. }
                | RepairAction::RemoveOrphanedArtifact
        )
    }

    pub fn severity(&self) -> DiagnosticSeverity {
        self.diagnostic_code()
            .severity()
            .unwrap_or(DiagnosticSeverity::Info)
    }

    pub fn repairability(&self) -> DiagnosticRepairability {
        if self.is_safe() {
            DiagnosticRepairability::Auto
        } else {
            DiagnosticRepairability::Manual
        }
    }

    pub fn diagnostic_code(&self) -> DiagnosticCode {
        diagnostic_code(self.diagnostic_code_str())
    }

    fn diagnostic_code_str(&self) -> &'static str {
        match self {
            RepairAction::PruneOrphanedUsage => "W-USAGE-ORPHAN",
            RepairAction::RepairLibraryIndex => "W-NO-PRIMARY",
            RepairAction::RepairSnippetIds => "W-ID-EMPTY",
            RepairAction::RepairTimestamps => "W-DUP-CHECK-SKIPPED",
            _ => "I-REPAIR-TX",
        }
    }

    /// Default per-finding category when no override is supplied.
    pub fn default_finding_category(&self) -> &'static str {
        match self {
            RepairAction::PruneOrphanedUsage => "usage",
            RepairAction::RepairLibraryIndex => "index",
            RepairAction::RepairSnippetIds => "ids",
            RepairAction::RepairTimestamps => "timestamps",
            _ => "transaction",
        }
    }

    /// Get the transaction ID for this action, if applicable.
    pub fn transaction_id(&self) -> Option<&str> {
        match self {
            RepairAction::RollbackTransaction { transaction_id }
            | RepairAction::ResumeCleanup { transaction_id }
            | RepairAction::FinalizeCommittedLocal { transaction_id }
            | RepairAction::CleanupLegacyCommitted { transaction_id }
            | RepairAction::CleanupLegacyRolledBack { transaction_id }
            | RepairAction::RemoveTerminalJournal { transaction_id } => Some(transaction_id),
            _ => None,
        }
    }
}

/// A single repair action identified during validation.
#[derive(Debug, Clone)]
pub struct RepairItem {
    /// Typed action category.
    pub action: RepairAction,
    /// Short category string (for display).
    pub category: String,
    /// Description of the problem found.
    pub problem: String,
    /// Proposed fix.
    pub fix: String,
    /// Whether this fix is safe to apply automatically.
    pub safe: bool,
    /// Target path for the repair action, if applicable.
    /// This replaces fragile string parsing of the problem description.
    pub target_path: Option<PathBuf>,
    pub severity: DiagnosticSeverity,
    pub repairability: DiagnosticRepairability,
    pub code: DiagnosticCode,
}

fn push_repair_item(
    report: &mut RepairReport,
    action: RepairAction,
    category: impl Into<String>,
    problem: String,
    fix: String,
    safe: Option<bool>,
    target_path: Option<PathBuf>,
) {
    let safe = safe.unwrap_or_else(|| action.is_safe());
    report.items.push(RepairItem {
        severity: action.severity(),
        repairability: action.repairability(),
        code: action.diagnostic_code(),
        action,
        category: category.into(),
        problem,
        fix,
        safe,
        target_path,
    });
}

/// Exit status for the repair command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairExitStatus {
    /// No issues found — nothing to repair.
    #[default]
    Clean,
    /// Issues found and all safe repairs applied successfully.
    Repaired,
    /// Issues found but some repairs failed.
    PartialFailure,
    /// Issues found but no safe repairs to apply (all unsafe).
    UnsafeOnly,
    /// Issues found, all of them safe to repair, but none were applied
    /// because neither `--apply` nor `--dry-run` was passed.
    FindingsSafe,
    /// Dry run completed — no changes made.
    DryRun,
}

/// Report emitted after repair analysis or application.
#[derive(Debug, Default)]
pub struct RepairReport {
    pub items: Vec<RepairItem>,
    pub backups: Vec<PathBuf>,
    pub applied: usize,
    pub skipped: usize,
    pub failed: usize,
    pub exit_status: RepairExitStatus,
}

/// Run the repair command.
///
/// # Modes
///
/// - `dry_run=true`: Analyse and print planned repairs without changes.
/// - `apply=true`: Create pre-repair backup, apply safe repairs, emit report.
/// - Neither: Print validation summary only.
///
/// The report is emitted exactly once, after all work is complete. This
/// ensures JSON counters and exit status reflect the final result.
pub fn run(
    dry_run: bool,
    apply: bool,
    library: Option<String>,
    json: bool,
) -> SnipResult<RepairExitStatus> {
    let mut report = RepairReport::default();

    collect_repair_candidates(&mut report, library.as_deref())?;

    collect_transaction_repairs(&mut report)?;

    // `--dry-run` wins over `--apply`: a dry run never writes, and
    // `command_behavior()` already classifies the dry-run spelling as
    // read-only, so honouring `--apply` here would contradict it.
    if apply && !dry_run && !report.items.is_empty() {
        let safe_items: Vec<RepairItem> = report.items.iter().filter(|i| i.safe).cloned().collect();

        if safe_items.is_empty() {
            report.exit_status = RepairExitStatus::UnsafeOnly;
            if json {
                emit_json_report(&report)?;
            } else {
                eprintln!("\nNo safe repairs to apply.");
                emit_human_report(&report);
            }
            return Ok(report.exit_status);
        }

        let backup_dir = create_repair_backup()?;
        report.backups.push(backup_dir);

        for item in &safe_items {
            match apply_repair(item) {
                Ok(()) => {
                    report.applied += 1;
                    eprintln!("  Applied: {} — {}", item.category, item.fix);
                }
                Err(e) => {
                    report.failed += 1;
                    eprintln!("  Failed:  {} — {} ({e})", item.category, item.fix);
                }
            }
        }

        report.skipped = report.items.len() - safe_items.len();

        if report.failed > 0 {
            report.exit_status = RepairExitStatus::PartialFailure;
        } else {
            report.exit_status = RepairExitStatus::Repaired;
        }
    } else if report.items.is_empty() {
        report.exit_status = RepairExitStatus::Clean;
    } else if dry_run {
        report.exit_status = RepairExitStatus::DryRun;
    } else {
        // Report-only mode changes nothing. Exit 10 (unsafe repairs pending)
        // is reserved for findings that actually await an operator decision;
        // safe-only findings are not "unsafe" and must not claim that code.
        let has_unsafe = report.items.iter().any(|i| !i.safe);
        report.exit_status = if has_unsafe {
            RepairExitStatus::UnsafeOnly
        } else {
            RepairExitStatus::FindingsSafe
        };
    }

    if dry_run {
        eprintln!("\n(dry run — no changes made)");
    }

    if json {
        emit_json_report(&report)?;
    } else {
        emit_human_report(&report);
    }

    Ok(report.exit_status)
}

/// Collect repair candidates from library validation.
fn collect_repair_candidates(report: &mut RepairReport, library: Option<&str>) -> SnipResult<()> {
    let mgr = match LibraryManager::new() {
        Ok(m) => m,
        Err(e) => {
            push_repair_item(
                report,
                RepairAction::RepairLibraryIndex,
                "config",
                format!("Failed to load library manager: {e}"),
                "Check ~/.config/snp/libraries.toml for corruption".to_string(),
                Some(false),
                None,
            );
            return Ok(());
        }
    };

    let scan = mgr.scan_libraries()?;
    let libraries_dir = mgr.get_libraries_dir().clone();

    let library_files: Vec<PathBuf> = if let Some(name) = library {
        let path = libraries_dir.join(format!("{name}.toml"));
        if path.exists() {
            vec![path]
        } else {
            return Err(SnipError::runtime_error(
                "Library not found",
                Some(&format!("No library named '{name}' exists")),
            ));
        }
    } else {
        scan.disk_library_paths()
    };

    let mut all_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Collected during the first pass below; reused for orphaned-usage
    // detection so each library file is parsed only once.
    let mut active_ids: Vec<String> = Vec::new();

    for lib_path in &library_files {
        match crate::library::load_library(lib_path) {
            Ok(snippets) => {
                for snippet in &snippets.snippets {
                    active_ids.push(snippet.id.clone());
                }
                for (i, snippet) in snippets.snippets.iter().enumerate() {
                    if snippet.id.is_empty() {
                        push_repair_item(
                            report,
                            RepairAction::RepairSnippetIds,
                            "ids",
                            format!(
                                "Snippet {} in '{}' has empty ID",
                                i,
                                lib_path.file_stem().unwrap_or_default().to_string_lossy()
                            ),
                            "Generate UUID for snippet".to_string(),
                            Some(false),
                            None,
                        );
                    } else if !all_ids.insert(snippet.id.clone()) {
                        push_repair_item(
                            report,
                            RepairAction::RepairSnippetIds,
                            "ids",
                            format!(
                                "Duplicate ID '{}' in '{}'",
                                snippet.id,
                                lib_path.file_stem().unwrap_or_default().to_string_lossy()
                            ),
                            "Regenerate duplicate ID".to_string(),
                            Some(false),
                            None,
                        );
                    }
                }

                for (i, snippet) in snippets.snippets.iter().enumerate() {
                    if snippet.created_at == 0 || snippet.updated_at == 0 {
                        push_repair_item(
                            report,
                            RepairAction::RepairTimestamps,
                            "timestamps",
                            format!(
                                "Snippet {} ('{}') in '{}' has zero timestamp",
                                i,
                                snippet.description,
                                lib_path.file_stem().unwrap_or_default().to_string_lossy()
                            ),
                            "Set timestamps to current time".to_string(),
                            Some(false),
                            None,
                        );
                    }
                }
            }
            Err(e) => {
                push_repair_item(
                    report,
                    RepairAction::RepairLibraryIndex,
                    "config",
                    format!(
                        "Failed to load '{}': {e}",
                        lib_path.file_stem().unwrap_or_default().to_string_lossy()
                    ),
                    "Check file for TOML syntax errors".to_string(),
                    Some(false),
                    None,
                );
            }
        }
    }

    // Check primary library selection via the shared index inspection so
    // `repair` classifies the same primary state as `validate`/`doctor`.
    // Rendering into `RepairItem` stays local to preserve repair semantics.
    match &scan.primary {
        crate::library::PrimaryState::FileMissing { name, .. } => {
            push_repair_item(
                report,
                RepairAction::RepairLibraryIndex,
                "primary",
                format!("Primary library '{name}' references missing file"),
                "Promote first available library to primary".to_string(),
                Some(false),
                None,
            );
        }
        crate::library::PrimaryState::NoPrimary { count } => {
            // No primary set — check if we can auto-assign
            if *count == 1 {
                let name = mgr
                    .list_libraries()
                    .first()
                    .map(|l| l.filename.clone())
                    .unwrap_or_default();
                push_repair_item(
                    report,
                    RepairAction::RepairLibraryIndex,
                    "primary",
                    "No primary library is set (only one library exists)".to_string(),
                    format!("Set '{name}' as primary"),
                    Some(false),
                    None,
                );
            } else if *count > 0 {
                push_repair_item(
                    report,
                    RepairAction::RepairLibraryIndex,
                    "primary",
                    "No primary library is set".to_string(),
                    "Run 'snp library set-primary <name>' to choose one".to_string(),
                    Some(false),
                    None,
                );
            }
        }
        crate::library::PrimaryState::Present { .. }
        | crate::library::PrimaryState::NoLibraries => {}
    }

    // Check for orphaned usage entries via the shared classifier so `repair`
    // and `validate` agree on which usage entries are orphaned.
    let usage_index = crate::usage::UsageIndex::load();
    let active_id_set: std::collections::HashSet<String> = active_ids.into_iter().collect();
    let usage_ids: Vec<String> = usage_index
        .entries()
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    let orphaned_count = crate::library::find_orphaned_ids(&active_id_set, &usage_ids).len();
    if orphaned_count > 0 {
        push_repair_item(
            report,
            RepairAction::PruneOrphanedUsage,
            "usage",
            format!("{orphaned_count} orphaned usage entries (snippets no longer exist)"),
            "Remove orphaned usage entries".to_string(),
            Some(true),
            None,
        );
    }

    Ok(())
}

/// Collect repair candidates from transaction journals using the complete
/// scanner and classifier. This discovers every transaction that needs
/// attention, including legacy terminal journals with artifacts.
fn collect_transaction_repairs(report: &mut RepairReport) -> SnipResult<()> {
    let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
    let inventory = crate::transaction::scan_transaction_journals(&state_dir)?;

    // Fail closed on corrupt journals.
    for corrupt in &inventory.corrupt {
        push_repair_item(
            report,
            RepairAction::RollbackTransaction {
                transaction_id: corrupt.path.display().to_string(),
            },
            "unsafe",
            format!(
                "Corrupt transaction journal '{}': {}",
                corrupt.path.display(),
                corrupt.error
            ),
            "Requires manual quarantine or deletion".to_string(),
            Some(false),
            Some(corrupt.path.clone()),
        );
    }

    for journal in &inventory.journals {
        let recovery_class =
            match crate::transaction::classify_journal_recovery(&state_dir, journal) {
                Ok(class) => class,
                Err(e) => {
                    // Unsafe artifact inspection failure — report as unsafe/manual.
                    push_repair_item(
                        report,
                        RepairAction::RollbackTransaction {
                            transaction_id: journal.id.clone(),
                        },
                        "unsafe",
                        format!(
                            "Transaction '{}' (op: {}) has unsafe artifacts: {e}",
                            crate::transaction::short_transaction_id(&journal.id),
                            journal.operation,
                        ),
                        "Requires manual investigation — preserve journal and artifacts"
                            .to_string(),
                        Some(false),
                        None,
                    );
                    continue;
                }
            };

        let action = match recovery_class {
            crate::transaction::RecoveryClass::Rollback => RepairAction::RollbackTransaction {
                transaction_id: journal.id.clone(),
            },
            crate::transaction::RecoveryClass::FinalizeCommittedLocal => {
                RepairAction::FinalizeCommittedLocal {
                    transaction_id: journal.id.clone(),
                }
            }
            crate::transaction::RecoveryClass::ResumeCleanup => RepairAction::ResumeCleanup {
                transaction_id: journal.id.clone(),
            },
            crate::transaction::RecoveryClass::CleanupLegacyCommitted => {
                RepairAction::CleanupLegacyCommitted {
                    transaction_id: journal.id.clone(),
                }
            }
            crate::transaction::RecoveryClass::CleanupLegacyRolledBack => {
                RepairAction::CleanupLegacyRolledBack {
                    transaction_id: journal.id.clone(),
                }
            }
            crate::transaction::RecoveryClass::RemoveTerminalJournal => {
                RepairAction::RemoveTerminalJournal {
                    transaction_id: journal.id.clone(),
                }
            }
            crate::transaction::RecoveryClass::UnsafeFailed => {
                push_repair_item(
                    report,
                    RepairAction::RollbackTransaction {
                        transaction_id: journal.id.clone(),
                    },
                    "unsafe",
                    format!(
                        "Transaction '{}' (op: {}) is in a Failed state",
                        crate::transaction::short_transaction_id(&journal.id),
                        journal.operation,
                    ),
                    "Requires manual investigation — preserve journal and artifacts".to_string(),
                    Some(false),
                    None,
                );
                continue;
            }
        };

        let fix = match &action {
            RepairAction::FinalizeCommittedLocal { .. } => {
                "Finalize committed-local transaction (complete pending, then clean up)"
            }
            RepairAction::ResumeCleanup { .. } => "Resume interrupted cleanup",
            RepairAction::RollbackTransaction { .. } => "Roll back interrupted transaction",
            RepairAction::CleanupLegacyCommitted { .. } => "Clean up legacy committed journal",
            RepairAction::CleanupLegacyRolledBack { .. } => "Clean up legacy rolled-back journal",
            RepairAction::RemoveTerminalJournal { .. } => "Remove terminal journal (no artifacts)",
            _ => "Repair transaction",
        };

        push_repair_item(
            report,
            action,
            "transaction",
            format!(
                "Transaction '{}' (op: {}, state: {:?})",
                crate::transaction::short_transaction_id(&journal.id),
                journal.operation,
                journal.state
            ),
            fix.to_string(),
            Some(true),
            None,
        );
    }

    // Scan for orphaned artifact directories — directories under
    // `artifacts/` that have no corresponding journal file.
    // This catches stale artifacts left behind by crashes during cleanup.
    collect_orphan_artifact_repairs(report, &state_dir)?;

    Ok(())
}

/// Scan the transaction artifact root for orphaned directories that have
/// no corresponding journal file. These waste disk space and may contain
/// sensitive staged content.
fn collect_orphan_artifact_repairs(report: &mut RepairReport, state_dir: &Path) -> SnipResult<()> {
    let artifacts_root = state_dir.join("artifacts");
    if !artifacts_root.exists() {
        return Ok(());
    }

    // Collect journal IDs from existing journal files.
    let mut journal_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    if state_dir.exists() {
        for entry in fs::read_dir(state_dir).map_err(|e| {
            SnipError::io_error(
                "read transaction state directory",
                state_dir.to_path_buf(),
                e,
            )
        })? {
            let entry = entry.map_err(|e| {
                SnipError::io_error("read transaction state entry", state_dir.to_path_buf(), e)
            })?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "toml")
                && path
                    .file_stem()
                    .is_some_and(|s| s.to_string_lossy().starts_with("txn-"))
                && let Some(stem) = path.file_stem()
            {
                let name = stem.to_string_lossy();
                if let Some(uuid) = name.strip_prefix("txn-") {
                    journal_ids.insert(uuid.to_string());
                }
            }
        }
    }

    for entry in fs::read_dir(&artifacts_root)
        .map_err(|e| SnipError::io_error("read artifacts directory", artifacts_root.clone(), e))?
    {
        let entry = entry
            .map_err(|e| SnipError::io_error("read artifacts entry", artifacts_root.clone(), e))?;
        let path = entry.path();
        if path.is_dir()
            && let Some(dir_name) = path.file_stem()
        {
            let id = dir_name.to_string_lossy().to_string();
            if !journal_ids.contains(&id) {
                push_repair_item(
                    report,
                    RepairAction::RemoveOrphanedArtifact,
                    "transaction",
                    format!(
                        "Orphaned transaction artifact directory '{}'",
                        path.display()
                    ),
                    "Remove orphaned artifact directory".to_string(),
                    Some(true),
                    Some(path.clone()),
                );
            }
        }
    }

    Ok(())
}

/// Apply a single safe repair.
fn apply_repair(item: &RepairItem) -> SnipResult<()> {
    // Test-only failure injection: fail for a specific transaction ID.
    #[cfg(feature = "test-support")]
    if let Some(tid) = item.action.transaction_id() {
        crate::test_failpoints::maybe_injected_error(&format!("repair-transaction-{tid}"))?;
    }

    match &item.action {
        RepairAction::PruneOrphanedUsage => {
            let mut usage_index = crate::usage::UsageIndex::load();
            let active_ids = collect_active_snippet_ids()?;
            usage_index.prune(&active_ids);
            usage_index.save()?;
        }
        RepairAction::RemoveOrphanedArtifact => {
            // Safe orphan deletion: use target_path (not string parsing),
            // validate containment, and reject symlinks.
            if let Some(ref path) = item.target_path {
                let state_dir =
                    crate::auto_sync::notification::derive_state_dir().join(".transaction");
                let artifacts_root = state_dir.join("artifacts");
                let canonical_root = artifacts_root
                    .canonicalize()
                    .unwrap_or(artifacts_root.clone());
                let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());

                if !canonical_path.starts_with(&canonical_root) {
                    return Err(SnipError::runtime_error(
                        "Orphaned artifact path traversal",
                        Some(&format!(
                            "Artifact directory {} is outside the transaction artifacts root {}",
                            path.display(),
                            canonical_root.display()
                        )),
                    ));
                }

                if path.is_symlink() {
                    return Err(SnipError::runtime_error(
                        "Orphaned artifact is a symlink",
                        Some(&format!(
                            "Refusing to remove symlinked artifact directory: {}",
                            path.display()
                        )),
                    ));
                }

                if path.exists() {
                    fs::remove_dir_all(path).map_err(|e| {
                        SnipError::io_error(
                            "remove orphaned artifact directory",
                            path.to_path_buf(),
                            e,
                        )
                    })?;
                }
            }
        }
        RepairAction::RollbackTransaction { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::Rollback,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "rollback transaction",
                    Some(&format!(
                        "Failed to rollback transaction '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::ResumeCleanup { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::ResumeCleanup,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "resume cleanup",
                    Some(&format!(
                        "Failed to resume cleanup for transaction '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::FinalizeCommittedLocal { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::FinalizeCommittedLocal,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "finalize committed-local",
                    Some(&format!(
                        "Failed to finalize transaction '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::CleanupLegacyCommitted { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::CleanupLegacyCommitted,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "cleanup legacy committed",
                    Some(&format!(
                        "Failed to cleanup legacy committed transaction '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::CleanupLegacyRolledBack { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::CleanupLegacyRolledBack,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "cleanup legacy rolled-back",
                    Some(&format!(
                        "Failed to cleanup legacy rolled-back transaction '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::RemoveTerminalJournal { transaction_id } => {
            let state_dir = crate::auto_sync::notification::derive_state_dir().join(".transaction");
            let sync_state_dir = crate::auto_sync::notification::derive_state_dir();
            crate::transaction::recover_transaction_by_id(
                &sync_state_dir,
                &state_dir,
                transaction_id,
                crate::transaction::RecoveryClass::RemoveTerminalJournal,
            )
            .map_err(|e| {
                SnipError::runtime_error(
                    "remove terminal journal",
                    Some(&format!(
                        "Failed to remove terminal journal '{transaction_id}': {e}"
                    )),
                )
            })?;
        }
        RepairAction::RepairLibraryIndex
        | RepairAction::RepairSnippetIds
        | RepairAction::RepairTimestamps => {
            // These require library file mutations — not safe for auto-apply
            // without the full library context. Return a descriptive error.
            return Err(SnipError::runtime_error(
                "Auto-repair not implemented for this category",
                Some(&format!(
                    "Action {:?} requires manual intervention or full library context",
                    item.action
                )),
            ));
        }
    }
    Ok(())
}

/// Collect all active snippet IDs across all libraries.
///
/// Fails closed: a library that cannot be read makes the ID set incomplete,
/// and pruning usage against an incomplete set would delete usage entries for
/// snippets that still exist.
fn collect_active_snippet_ids() -> SnipResult<Vec<String>> {
    let mgr = LibraryManager::new()?;
    let scan = mgr.scan_libraries()?;
    collect_active_snippet_ids_from(&scan.disk_library_paths())
}

/// Collect the snippet IDs held by the given library files.
///
/// Fails closed: one unreadable library aborts the collection rather than
/// yielding a partial ID set.
fn collect_active_snippet_ids_from(library_paths: &[PathBuf]) -> SnipResult<Vec<String>> {
    let mut ids = Vec::new();
    for path in library_paths {
        let snippets = crate::library::load_library(path)?;
        for snippet in &snippets.snippets {
            ids.push(snippet.id.clone());
        }
    }
    Ok(ids)
}

/// Create a timestamped, manifest-backed repair backup restorable by `snp restore`.
///
/// Uses the shared copy-source admission half and the same
/// [`super::backup_archive::atomic_write_backup`] writer as `snp backup`, so
/// symlink / non-regular / escaped sources fail the repair before any mutation
/// and the backup carries a `manifest.toml`.
fn create_repair_backup() -> SnipResult<PathBuf> {
    use super::backup_archive::{
        BackupEntryKind, BackupManifest, BackupManifestEntry, atomic_write_backup,
        read_for_snapshot, sha256_hex, validate_canonical_containment,
    };

    let config_dir = crate::utils::config::get_config_dir();
    let canonical_config = config_dir.canonicalize().map_err(|e| {
        SnipError::io_error(
            "canonicalize config directory for repair backup",
            &config_dir,
            e,
        )
    })?;
    let backup_root = config_dir.join("backups");
    fs::create_dir_all(&backup_root)
        .map_err(|e| SnipError::io_error("create backup directory", backup_root.clone(), e))?;

    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::macros::format_description!(
            "[year][month][day]_[hour][minute][second]"
        ))
        .map_err(|e| {
            SnipError::runtime_error("format repair backup timestamp", Some(&e.to_string()))
        })?;
    let backup_dir = backup_root.join(format!("repair-{timestamp}-{}", uuid::Uuid::new_v4()));
    let staging_dir = backup_dir.with_extension(format!("staging.{}", uuid::Uuid::new_v4()));

    let mut manifest = BackupManifest {
        schema: 1,
        created_at_unix_ms: (time::OffsetDateTime::now_utc()
            .unix_timestamp_nanos()
            .div_euclid(1_000_000)) as i64,
        snip_it_version: crate::diagnostics::version().to_string(),
        layout: "directory".to_string(),
        files: Vec::new(),
    };
    let mut backup_files: Vec<(String, String, Vec<u8>)> = Vec::new();

    let libraries_dir = config_dir.join("libraries");
    if libraries_dir.exists() {
        let entries: Vec<_> = fs::read_dir(&libraries_dir)
            .map_err(|e| SnipError::io_error("read libraries directory", libraries_dir.clone(), e))?
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.ends_with(".toml") && !name.starts_with('.')
            })
            .collect();
        for entry in &entries {
            let file_name = entry.file_name().to_string_lossy().to_string();
            let src = entry.path();
            validate_canonical_containment(&src, &canonical_config, "library file")?;
            let bytes = read_for_snapshot(&src, "library")?;
            let sha = sha256_hex(&bytes);
            let rel = format!("libraries/{file_name}");
            manifest.files.push(BackupManifestEntry {
                path: rel.clone(),
                kind: BackupEntryKind::Library,
                size: bytes.len() as u64,
                sha256: sha,
            });
            backup_files.push((rel, BackupEntryKind::Library.to_string(), bytes));
        }
    }

    let config_file = config_dir.join("libraries.toml");
    if config_file.exists() {
        validate_canonical_containment(&config_file, &canonical_config, "libraries index")?;
        let bytes = read_for_snapshot(&config_file, "libraries index")?;
        let sha = sha256_hex(&bytes);
        manifest.files.push(BackupManifestEntry {
            path: "libraries.toml".to_string(),
            kind: BackupEntryKind::Index,
            size: bytes.len() as u64,
            sha256: sha,
        });
        backup_files.push((
            "libraries.toml".to_string(),
            BackupEntryKind::Index.to_string(),
            bytes,
        ));
    }

    let usage_file = config_dir.join("usage.toml");
    if usage_file.exists() {
        validate_canonical_containment(&usage_file, &canonical_config, "usage")?;
        let bytes = read_for_snapshot(&usage_file, "usage")?;
        let sha = sha256_hex(&bytes);
        manifest.files.push(BackupManifestEntry {
            path: "usage.toml".to_string(),
            kind: BackupEntryKind::Usage,
            size: bytes.len() as u64,
            sha256: sha,
        });
        backup_files.push((
            "usage.toml".to_string(),
            BackupEntryKind::Usage.to_string(),
            bytes,
        ));
    }

    manifest.files.sort_by(|a, b| a.path.cmp(&b.path));
    let file_refs: Vec<(&str, &str, &[u8])> = backup_files
        .iter()
        .map(|(path, kind, bytes)| (path.as_str(), kind.as_str(), bytes.as_slice()))
        .collect();
    atomic_write_backup(&staging_dir, &backup_dir, &file_refs, &manifest)?;
    Ok(backup_dir)
}

/// Emit the repair report in human-readable format.
fn emit_human_report(report: &RepairReport) {
    eprintln!();
    eprintln!("Repair Report");
    eprintln!("=============");

    if report.items.is_empty() {
        eprintln!("No issues found. All good!");
        return;
    }

    let safe_count = report.items.iter().filter(|i| i.safe).count();
    let unsafe_count = report.items.len() - safe_count;

    eprintln!(
        "\nFound {} issue(s) ({} safe, {} require manual review):",
        report.items.len(),
        safe_count,
        unsafe_count
    );

    for (i, item) in report.items.iter().enumerate() {
        let marker = if item.safe { "auto" } else { "manual" };
        eprintln!(
            "\n  {}. [{}] {} — {}",
            i + 1,
            marker,
            item.category,
            item.problem
        );
        eprintln!("     Fix: {}", item.fix);
    }

    if !report.backups.is_empty() {
        eprintln!("\nBackups:");
        for backup in &report.backups {
            eprintln!("  {}", backup.display());
        }
    }

    if report.applied > 0 || report.skipped > 0 || report.failed > 0 {
        eprintln!("\nResults:");
        if report.applied > 0 {
            eprintln!("  Applied:  {}", report.applied);
        }
        if report.skipped > 0 {
            eprintln!(
                "  Skipped:  {} (unsafe, requires manual fix)",
                report.skipped
            );
        }
        if report.failed > 0 {
            eprintln!("  Failed:   {}", report.failed);
        }
    }
}

/// Emit the repair report in JSON format.
fn emit_json_report(report: &RepairReport) -> SnipResult<()> {
    #[derive(serde::Serialize)]
    struct JsonRepairItem {
        action: String,
        category: String,
        transaction_id: Option<String>,
        problem: String,
        fix: String,
        safe: bool,
    }

    #[derive(serde::Serialize)]
    struct JsonReport {
        items: Vec<JsonRepairItem>,
        backups: Vec<String>,
        applied: usize,
        skipped: usize,
        failed: usize,
        exit_status: String,
    }

    let exit_status = match report.exit_status {
        RepairExitStatus::Clean => "clean",
        RepairExitStatus::Repaired => "repaired",
        RepairExitStatus::PartialFailure => "partial_failure",
        RepairExitStatus::UnsafeOnly => "unsafe_only",
        RepairExitStatus::FindingsSafe => "findings_safe",
        RepairExitStatus::DryRun => "dry_run",
    };

    let json = JsonReport {
        items: report
            .items
            .iter()
            .map(|i| JsonRepairItem {
                action: format!("{:?}", i.action),
                category: i.category.clone(),
                transaction_id: i.action.transaction_id().map(String::from),
                problem: i.problem.clone(),
                fix: i.fix.clone(),
                safe: i.safe,
            })
            .collect(),
        backups: report
            .backups
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        applied: report.applied,
        skipped: report.skipped,
        failed: report.failed,
        exit_status: exit_status.to_string(),
    };

    let output = serde_json::to_string_pretty(&json)
        .map_err(|e| SnipError::runtime_error("serialize repair report", Some(&e.to_string())))?;
    println!("{output}");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_repair_report_default() {
        let report = RepairReport::default();
        assert!(report.items.is_empty());
        assert_eq!(report.applied, 0);
    }

    #[test]
    fn test_repair_item_creation() {
        let mut report = RepairReport::default();
        push_repair_item(
            &mut report,
            RepairAction::PruneOrphanedUsage,
            "usage",
            "orphaned entries".to_string(),
            "prune".to_string(),
            Some(true),
            None,
        );
        let item = &report.items[0];
        assert!(item.safe);
        assert_eq!(item.category, "usage");
        assert_eq!(item.action, RepairAction::PruneOrphanedUsage);
        assert_eq!(item.code, "W-USAGE-ORPHAN");
    }

    #[test]
    fn test_repair_action_repairability_matches_is_safe() {
        let actions = [
            RepairAction::PruneOrphanedUsage,
            RepairAction::RollbackTransaction {
                transaction_id: "tx".to_string(),
            },
            RepairAction::ResumeCleanup {
                transaction_id: "tx".to_string(),
            },
            RepairAction::FinalizeCommittedLocal {
                transaction_id: "tx".to_string(),
            },
            RepairAction::CleanupLegacyCommitted {
                transaction_id: "tx".to_string(),
            },
            RepairAction::CleanupLegacyRolledBack {
                transaction_id: "tx".to_string(),
            },
            RepairAction::RemoveTerminalJournal {
                transaction_id: "tx".to_string(),
            },
            RepairAction::RemoveOrphanedArtifact,
            RepairAction::RepairLibraryIndex,
            RepairAction::RepairSnippetIds,
            RepairAction::RepairTimestamps,
        ];
        for action in &actions {
            let safe = action.is_safe();
            let auto = action.repairability() == DiagnosticRepairability::Auto;
            assert_eq!(safe, auto, "mismatch for {action:?}");
        }
    }

    #[test]
    fn test_collect_active_snippet_ids_fails_closed_on_unreadable_library() {
        let dir = tempfile::tempdir().expect("temp dir");
        let readable = dir.path().join("readable.toml");
        fs::write(
            &readable,
            "[[snippets]]\nid = \"live-1\"\ndescription = \"live\"\ncommand = \"echo hi\"\n",
        )
        .expect("write readable library");
        let unreadable = dir.path().join("unreadable.toml");
        fs::write(&unreadable, "[[snippets]\nid = \"broken\"\n").expect("write broken library");

        let ids = collect_active_snippet_ids_from(&[readable.clone(), unreadable.clone()]);
        assert!(
            ids.is_err(),
            "an unreadable library must abort the collection instead of \
             yielding a partial ID set"
        );

        let ids = collect_active_snippet_ids_from(&[readable]).expect("readable libraries");
        assert_eq!(ids, vec!["live-1".to_string()]);
    }
}
