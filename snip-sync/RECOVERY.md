# Snip-Sync backup and recovery

Run the daemon behind its normal transport boundary. This guide is for an operator
with access to the database file, not a client or a public backup endpoint.

## Capture a consistent backup

Use Python 3.10+ with SQLite on a local POSIX filesystem supporting hard links.
As the service user, create an owner-only destination directory on sufficient
storage, then run (replace the example paths with the effective database path
and a new snapshot filename):

```sh
install -d -m 0700 /srv/snip-backups
python3 snip-sync/scripts/sqlite-snapshot.py /var/lib/snip-sync/snippets.db /srv/snip-backups/snapshot-001.db
```

The SQLite online backup API includes committed pages still in WAL without
stopping the daemon. Do **not** copy just the main file, remove a `-wal` or `-shm`
file, or copy a live DB file set with an ordinary file-copy command. The
helper opens the source read-only, stages a mode-0600 snapshot, validates
SQLite integrity, and publishes a standalone database without replacing an
existing destination. A read-only WAL connection may still need access to
the WAL/shared-memory sidecars. Run it on the DB host as the service account.
If a live snapshot cannot complete, investigate before retrying; a cleanly
stopped daemon is a conservative backup window.

Back up the effective config, premade library directory, and any separate
proxy configuration in a protected store. Files may contain metrics
passwords, server metadata, credential verifiers, ciphertext, and possibly
legacy plaintext snippets. Encrypt the backups at rest, restrict access to
operators, and keep a separate protected copy off-host. Server snapshots are
not a replacement for clients' protected credential/key backups. Never log
credentials or include them in a restore report.

## Rehearse recovery before replacing anything

1. Select a known snapshot. Keep the original and current database intact.
   Make a new private recovery directory owned by the target service user.
2. Use the same helper to produce a new DB path from the snapshot, so the
   original remains untouched and the result is integrity-checked. Ensure
   the new directory and DB remain 0700 and 0600 respectively.
3. Start the **same tested Snip-Sync version** with the recovered DB and
   separate config/state/data paths, using private listener ports and no
   public routes. Keep ordinary production untouched. For a rehearsal use
   synthetic data and a disposable credential; deeper production checks
   require a separately authorized recovery environment.
4. Check health, authenticate an existing test account and read its
   libraries/snippets, including deletion state. Restart the instance and
   check again. Record elapsed time and recovered snapshot age without
   recording user data. Plan cutover separately; do not overwrite any
   running DB or mix the recovered DB with old WAL sidecars.

Set backup cadence from your recovery-point objective (e.g. nightly for a
small team), regularly verify old snapshots and rehearse recovery monthly
and before schema upgrades. Keep multiple generations across distinct
storage, then expire them using your retention policy only after a verified
new backup. Monitor time, failures, backup age, and available space.

CI rehearses snapshot/restore of synthetic committed WAL data and checks
account, snippet, and tombstone persistence. It is not certification of
site-specific restoration, remote storage, proxy routing, or disaster recovery.
