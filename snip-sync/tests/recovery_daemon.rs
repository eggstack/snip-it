#![cfg(target_os = "linux")]

use snip_proto::{
    PushSnippetsRequest, RegisterRequest, Snippet, SyncRequest,
    snippet_sync_client::SnippetSyncClient,
};
use std::os::unix::fs::PermissionsExt;
use std::{
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tonic::transport::{Channel, Endpoint};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // Test-owned child only; use the production graceful signal.
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.0.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

async fn start(root: &Path, database: &Path) -> (Daemon, SnippetSyncClient<Channel>) {
    let grpc = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = grpc.local_addr().unwrap().port();
    let http_port = http.local_addr().unwrap().port();
    let config = root.join("config.toml");
    std::fs::write(&config, "").unwrap();
    drop((grpc, http));
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_snip-sync"))
            .arg("serve")
            .env_clear()
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("CONFIG_PATH", config)
            .env("SNIP_SYNC_STATE_DIR", root.join("lock"))
            .env("DATABASE_URL", database)
            .env("SNIP_SYNC_ALLOW_HTTP", "true")
            .env("GRPC_HOST", "127.0.0.1")
            .env("HTTP_HOST", "127.0.0.1")
            .env("GRPC_PORT", port.to_string())
            .env("HTTP_PORT", http_port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn disposable daemon"),
    );
    let endpoint = Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect_timeout(Duration::from_millis(250))
        .timeout(Duration::from_secs(10));
    let conn = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(c) = endpoint.connect().await {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("disposable daemon listens");
    (daemon, SnippetSyncClient::new(conn))
}

fn snapshot(source: &Path, target: &Path) {
    assert!(
        Command::new("python3")
            .arg("-I")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sqlite-snapshot.py"))
            .arg(source)
            .arg(target)
            .status()
            .expect("run snapshot helper")
            .success()
    );
}

#[tokio::test]
async fn daemon_recovers_registered_account_and_committed_snippets() {
    let initial = tempfile::tempdir().unwrap();
    let recovery = tempfile::tempdir().unwrap();
    let backup = tempfile::tempdir().unwrap();
    for dir in [&initial, &recovery, &backup] {
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let live = initial.path().join("live.db");
    let saved = backup.path().join("snapshot.db");
    let restored = recovery.path().join("restore.db");
    let (daemon, mut client) = start(initial.path(), &live).await;
    let account = client
        .register(RegisterRequest::default())
        .await
        .expect("register disposable account")
        .into_inner();
    assert!(account.success);
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let sample = |deleted| Snippet {
        id: uuid::Uuid::new_v4().to_string(),
        device_id: account.device_id.clone(),
        command: "echo recovery-fixture".into(),
        created_at: now,
        updated_at: now,
        deleted,
        ..Default::default()
    };
    let visible = sample(false);
    let tombstone = sample(true);
    let pushed = client
        .push_snippets(PushSnippetsRequest {
            api_key: account.api_key.clone(),
            snippets: vec![visible.clone(), tombstone.clone()],
            ..Default::default()
        })
        .await
        .expect("push fixtures")
        .into_inner();
    assert_eq!(pushed.accepted_count, 2);
    snapshot(&live, &saved); // Source daemon is still running.
    drop(client);
    drop(daemon);
    snapshot(&saved, &restored);

    for _ in 0..2 {
        let (recovered, mut client) = start(recovery.path(), &restored).await;
        let rows = client
            .sync(SyncRequest {
                api_key: account.api_key.clone(),
                ..Default::default()
            })
            .await
            .expect("authenticate and read from fresh daemon")
            .into_inner()
            .snippets;
        assert!(
            rows.iter()
                .any(|row| row.id == visible.id && !row.deleted && row.command == visible.command)
        );
        assert!(rows.iter().any(|row| row.id == tombstone.id && row.deleted));
        drop(client);
        drop(recovered);
    }
}
