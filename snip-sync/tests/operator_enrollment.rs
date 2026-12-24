#![cfg(unix)]

use snip_proto::{ListLibrariesRequest, RegisterRequest, snippet_sync_client::SnippetSyncClient};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_account_works_with_hosted_registration_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("snippets.db");
    let config = dir.path().join("server.toml");
    let credential = dir.path().join("key");
    std::fs::write(&config, "").unwrap();
    let db = snip_sync::Database::connect(db_path.to_str().unwrap(), 1)
        .await
        .unwrap();
    db.pool().close().await;

    let grpc = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let http = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let grpc_port = grpc.local_addr().unwrap().port().to_string();
    let http_port = http.local_addr().unwrap().port().to_string();
    drop((grpc, http));
    let command = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_snip-sync"));
        c.env_clear()
            .env("HOME", dir.path())
            .env("CONFIG_PATH", &config)
            .env("DATABASE_URL", &db_path)
            .env("SNIP_SYNC_STATE_DIR", dir.path().join("state"))
            .env("SNIP_SYNC_ALLOW_HTTP", "true")
            .env("SNIP_SYNC_HOSTED", "true")
            .env("GRPC_PORT", &grpc_port)
            .env("HTTP_PORT", &http_port);
        c
    };
    let provision = || {
        command()
            .arg("provision-account")
            .arg("--output")
            .arg(&credential)
            .output()
            .unwrap()
    };
    let result = provision();
    assert!(result.status.success(), "operator command failed");
    let key = std::fs::read_to_string(&credential).unwrap();
    assert_eq!(
        std::fs::metadata(&credential).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains(key.trim()));
    assert!(!String::from_utf8_lossy(&result.stderr).contains(key.trim()));
    assert!(
        !provision().status.success(),
        "must not overwrite a credential"
    );
    assert!(std::fs::read_to_string(&credential).unwrap() == key);

    let _daemon = Daemon(
        command()
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        let url = format!("http://127.0.0.1:{grpc_port}");
        let mut client = loop {
            if let Ok(client) = SnippetSyncClient::connect(url.clone()).await {
                break client;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let mut request = tonic::Request::new(ListLibrariesRequest::default());
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", key.trim()).parse().unwrap(),
        );
        let result = client.list_libraries(request).await.unwrap().into_inner();
        assert_eq!(result.libraries.len(), 1);
        let denied = client
            .register(RegisterRequest::default())
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    })
    .await
    .expect("local daemon did not finish the enrollment check");
}
