use std::path::Path;

#[cfg(unix)]
pub fn run(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use snip_sync::{Config, Database, paths, server_lock::ServerLock};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let config = Config::load()?;
    let database = Path::new(&config.db_path);
    if config.db_path.starts_with("sqlite:") || !database.is_file() {
        return Err(
            "Provisioning requires the configured database to be an existing SQLite file path"
                .into(),
        );
    }
    let _lock = ServerLock::try_acquire(&paths::state_dir())?;

    // Finish writing the protected credential before changing the database.
    // If account creation fails, this file contains an unactivated key and
    // must be discarded. Neither the key nor the output path is logged.
    let key = uuid::Uuid::new_v4().to_string();
    let mut credential = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)?;
    writeln!(credential, "{key}")?;
    credential.sync_all()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let account = runtime.block_on(async {
        let db = Database::connect(&config.db_path, config.db_max_connections).await?;
        db.create_user(&key).await
    });
    let account = account.map_err(
        |_| "Account creation failed; discard the credential output rather than distributing it",
    )?;
    println!("Created account {account}; credential written to the requested file");
    Ok(())
}

#[cfg(not(unix))]
pub fn run(_output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Err("Offline provisioning requires Unix private-file permissions".into())
}
