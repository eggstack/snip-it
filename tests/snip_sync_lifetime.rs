//! Server lifetime regression test.
//!
//! Launches `snip-sync serve` in an isolated environment and confirms
//! that a healthy server remains running beyond 30 seconds (the former
//! timeout boundary). The test is marked `#[ignore]` so routine CI
//! stays fast; invoke it explicitly with:
//!
//! ```text
//! cargo test --test snip_sync_lifetime -- --ignored --test-threads=1
//! ```

use std::io::{BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

fn check_health(addr: SocketAddr) -> bool {
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if stream.write_all(request).is_err() {
        return false;
    }
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    if n == 0 {
        return false;
    }
    let resp = String::from_utf8_lossy(&buf[..n]);
    resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.0 200")
}

fn http_response(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    String::from_utf8(response).unwrap()
}

fn read_keep_alive_response(reader: &mut std::io::BufReader<TcpStream>) -> String {
    let mut headers = Vec::new();
    loop {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).unwrap();
        if line == b"\r\n" || line.is_empty() {
            break;
        }
        headers.extend_from_slice(&line);
    }
    let header_text = String::from_utf8(headers).unwrap();
    let content_length = header_text
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length: ")
                .and_then(|length| length.parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    format!("{header_text}\r\n{}", String::from_utf8_lossy(&body))
}

fn find_snip_sync_binary() -> String {
    if let Some(path) = option_env!("CARGO_BIN_EXE_snip-sync") {
        return path.to_owned();
    }
    let test_bin = std::env::current_exe().expect("current_exe should be set");
    let deps_dir = test_bin.parent().expect("test binary should have a parent");
    let target_debug = deps_dir
        .parent()
        .expect("deps should be under target/debug");
    let snip_sync_bin = target_debug.join("snip-sync");
    if snip_sync_bin.exists() {
        return snip_sync_bin.to_str().unwrap().to_string();
    }
    panic!("Cannot find snip-sync binary. Build it first with: cargo build -p snip-sync");
}

fn reserve_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();
    drop(listener);
    port
}

/// Wait for a child process to exit within a bounded deadline.
/// If the deadline is exceeded, kill the process and panic.
fn wait_for_exit(child: &mut std::process::Child, deadline: Duration) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if start.elapsed() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("server process did not exit within {deadline:?}");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("failed to wait on server process: {e}"),
        }
    }
}

fn stop_server(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    child.kill().expect("failed to stop server process");
}

/// Spawn the server on specific ports. Returns (child, http_addr).
fn start_server_on_ports(
    tmp: &tempfile::TempDir,
    grpc_port: u16,
    http_port: u16,
) -> (std::process::Child, SocketAddr) {
    start_server_on_ports_with_http_config(tmp, grpc_port, http_port, false, false)
}

fn start_server_on_ports_with_http_config(
    tmp: &tempfile::TempDir,
    grpc_port: u16,
    http_port: u16,
    expose_metrics: bool,
    allow_all_origins: bool,
) -> (std::process::Child, SocketAddr) {
    start_server_on_ports_with_http_config_and_budget(
        tmp,
        grpc_port,
        http_port,
        expose_metrics,
        allow_all_origins,
        None,
    )
}

fn start_server_on_ports_with_http_config_and_budget(
    tmp: &tempfile::TempDir,
    grpc_port: u16,
    http_port: u16,
    expose_metrics: bool,
    allow_all_origins: bool,
    metrics_auth_failures_per_minute: Option<u32>,
) -> (std::process::Child, SocketAddr) {
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let config_path = config_dir.join("config.toml");
    std::fs::write(&config_path, "").unwrap();

    let exe = find_snip_sync_binary();
    let mut command = Command::new(exe);
    command
        .arg("serve")
        .env("CONFIG_PATH", &config_path)
        .env("DATABASE_URL", data_dir.join("test.db"))
        .env("SNIP_SYNC_ALLOW_HTTP", "true")
        .env("SNIP_SYNC_STATE_DIR", state_dir.to_str().unwrap())
        .env("GRPC_HOST", "127.0.0.1")
        .env("HTTP_HOST", "127.0.0.1")
        .env("GRPC_PORT", grpc_port.to_string())
        .env("HTTP_PORT", http_port.to_string())
        .env(
            "CORS_ALLOWED_ORIGINS",
            if expose_metrics {
                "https://example.com"
            } else {
                ""
            },
        )
        .env(
            "CORS_ALLOW_ALL",
            if allow_all_origins { "true" } else { "false" },
        )
        .env_remove("METRICS_USERNAME")
        .env_remove("METRICS_PASSWORD")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if expose_metrics {
        command.env("METRICS_USERNAME", "user");
        command.env("METRICS_PASSWORD", "pass");
    }
    if let Some(budget) = metrics_auth_failures_per_minute {
        command.env("METRICS_AUTH_FAILURES_PER_MINUTE", budget.to_string());
    }
    let mut child = command.spawn().expect("failed to spawn snip-sync serve");

    let _stderr = child.stderr.take().unwrap();

    let http_addr: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();
    let start = std::time::Instant::now();
    // A loaded CI runner needs more than the old 10s budget to spawn the
    // server and complete its first health check.
    let deadline = Duration::from_secs(60);
    loop {
        if start.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not become healthy within {deadline:?}");
        }
        if check_health(http_addr) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    (child, http_addr)
}

/// Spawn the server on random ports. Returns (child, http_addr, grpc_port, http_port).
fn start_server(tmp: &tempfile::TempDir) -> (std::process::Child, SocketAddr, u16, u16) {
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (child, http_addr) = start_server_on_ports(tmp, grpc_port, http_port);
    (child, http_addr, grpc_port, http_port)
}

#[test]
#[ignore = "runs for 35+ seconds; invoke explicitly with --ignored"]
fn server_remains_healthy_beyond_30_seconds() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, http_addr, _grpc, _http) = start_server(&tmp);

    assert!(
        check_health(http_addr),
        "server should be healthy immediately"
    );

    std::thread::sleep(Duration::from_secs(35));

    assert!(
        check_health(http_addr),
        "server should still be healthy after 35s"
    );

    stop_server(&mut child);

    let status = wait_for_exit(&mut child, Duration::from_secs(15));

    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.code(),
            Some(0),
            "server should exit normally (code 0), not via signal: {:?}",
            status.signal()
        );
    }

    drop(tmp);
}

#[test]
fn http_health_head_metrics_disabled_and_fallback_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, http_addr, _grpc, _http) = start_server(&tmp);

    let health = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains("\"status\":\"healthy\""), "{health}");
    assert!(
        health.contains("x-content-type-options: nosniff"),
        "{health}"
    );
    assert!(health.contains("x-frame-options: DENY"), "{health}");
    assert!(health.contains("cache-control: no-store"), "{health}");

    let head = http_response(
        http_addr,
        "HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        !head.contains("\"status\""),
        "HEAD must not include a body: {head}"
    );
    let content_length = |response: &str| {
        response
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ").map(str::to_owned))
    };
    assert_eq!(content_length(&head), content_length(&health));

    let queried = http_response(
        http_addr,
        "GET /health?probe=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(queried.starts_with("HTTP/1.1 200"), "{queried}");

    let unsupported = http_response(
        http_addr,
        "PUT /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(unsupported.starts_with("HTTP/1.1 405"), "{unsupported}");
    assert!(
        unsupported
            .lines()
            .find(|line| line.starts_with("allow:"))
            .is_some_and(|line| line.replace(' ', "") == "allow:GET,HEAD"),
        "{unsupported}"
    );

    let body = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 3\r\nConnection: close\r\n\r\nx=y",
    );
    assert!(
        !body.starts_with("HTTP/1.1 200"),
        "body-bearing request was not rejected: {body}"
    );
    assert!(
        !body.contains("\"status\":\"healthy\""),
        "body-bearing request reached handler: {body}"
    );

    let metrics = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(metrics.starts_with("HTTP/1.1 404"), "{metrics}");

    let missing = http_response(
        http_addr,
        "GET /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert!(
        missing.contains("x-content-type-options: nosniff"),
        "{missing}"
    );
    assert!(missing.contains("x-frame-options: DENY"), "{missing}");
    assert!(missing.contains("cache-control: no-store"), "{missing}");

    let stream = TcpStream::connect_timeout(&http_addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = std::io::BufReader::new(stream);
    reader
        .get_mut()
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .unwrap();
    assert!(read_keep_alive_response(&mut reader).starts_with("HTTP/1.1 200"));
    std::thread::sleep(Duration::from_secs(2));
    reader
        .get_mut()
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(read_keep_alive_response(&mut reader).starts_with("HTTP/1.1 200"));

    stop_server(&mut child);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

#[test]
fn http_metrics_auth_and_cors_preflight_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) =
        start_server_on_ports_with_http_config(&tmp, grpc_port, http_port, true, false);

    let unauthorized = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");
    // RFC 9110 §11.1: a 401 must carry a challenge, otherwise clients cannot
    // learn the scheme and browsers will not prompt for credentials.
    assert!(
        unauthorized
            .to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"metrics\""),
        "{unauthorized}"
    );
    let invalid = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic !!!\r\nConnection: close\r\n\r\n",
    );
    assert!(invalid.starts_with("HTTP/1.1 401"), "{invalid}");
    assert!(
        invalid
            .to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"metrics\""),
        "{invalid}"
    );
    let authorized = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n",
    );
    assert!(authorized.starts_with("HTTP/1.1 200"), "{authorized}");
    assert!(
        authorized.contains("snip_sync_auth_failures_total"),
        "{authorized}"
    );
    assert!(
        authorized.contains("x-content-type-options: nosniff"),
        "{authorized}"
    );
    let head_metrics = http_response(
        http_addr,
        "HEAD /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n",
    );
    assert!(head_metrics.starts_with("HTTP/1.1 200"), "{head_metrics}");
    assert!(
        !head_metrics.contains("snip_sync_auth_failures_total"),
        "HEAD must suppress metrics bytes: {head_metrics}"
    );
    let content_length = |response: &str| {
        response
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ").map(str::to_owned))
    };
    assert_eq!(content_length(&head_metrics), content_length(&authorized));

    let preflight = http_response(
        http_addr,
        "OPTIONS /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nAccess-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: content-type,authorization\r\nConnection: close\r\n\r\n",
    );
    assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
    assert!(
        preflight.contains("access-control-allow-origin: https://example.com"),
        "{preflight}"
    );
    assert!(
        preflight.contains("access-control-allow-methods: GET"),
        "{preflight}"
    );
    assert!(
        preflight.contains("access-control-allow-headers: content-type,authorization"),
        "{preflight}"
    );

    stop_server(&mut child);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

#[test]
fn http_metrics_auth_failures_are_rate_limited() {
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) = start_server_on_ports_with_http_config_and_budget(
        &tmp,
        grpc_port,
        http_port,
        true,
        false,
        Some(2),
    );

    let unauthorized = "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";

    // The first failures fit the budget and keep the ordinary 401 challenge.
    for attempt in 1..=2 {
        let response = http_response(http_addr, unauthorized);
        assert!(
            response.starts_with("HTTP/1.1 401"),
            "attempt {attempt} should be 401: {response}"
        );
        assert!(
            response
                .to_ascii_lowercase()
                .contains("www-authenticate: basic realm=\"metrics\""),
            "attempt {attempt} should still carry the challenge: {response}"
        );
    }

    // The next failure exceeds the failure budget.
    let throttled = http_response(http_addr, unauthorized);
    assert!(
        throttled.starts_with("HTTP/1.1 429"),
        "the budget must throttle further guesses: {throttled}"
    );
    assert!(
        throttled.to_ascii_lowercase().contains("retry-after: 60"),
        "a 429 must advertise the window: {throttled}"
    );
    assert!(
        !throttled.to_ascii_lowercase().contains("www-authenticate"),
        "a throttled response must not invite another credential attempt: {throttled}"
    );
    assert_security_headers_present(&throttled);

    // Correct credentials never consult the failure budget, so an attacker
    // cannot deny the operator their own scrape.
    let authorized = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n",
    );
    assert!(
        authorized.starts_with("HTTP/1.1 200"),
        "a valid scrape must still succeed after the budget is exhausted: {authorized}"
    );
    assert!(
        authorized.contains("snip_sync_auth_failures_total"),
        "{authorized}"
    );

    stop_server(&mut child);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

#[test]
fn http_allow_all_cors_is_available_for_loopback_server() {
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) =
        start_server_on_ports_with_http_config(&tmp, grpc_port, http_port, false, true);

    let response = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://arbitrary.example\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.contains("access-control-allow-origin: *"),
        "{response}"
    );

    let preflight = http_response(
        http_addr,
        "OPTIONS /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://arbitrary.example\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: x-custom\r\nConnection: close\r\n\r\n",
    );
    assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
    assert!(
        preflight.contains("access-control-allow-origin: *"),
        "{preflight}"
    );
    assert!(
        preflight.contains("access-control-allow-methods: *"),
        "{preflight}"
    );
    assert!(
        preflight.contains("access-control-allow-headers: *"),
        "{preflight}"
    );

    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

fn response_headers(response: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let mut lines = response.lines();
    let _status = lines.next();
    for line in lines {
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    headers
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

/// Split a comma-separated header (e.g. `Vary`) into lowercase tokens.
fn header_tokens(headers: &[(String, String)], name: &str) -> Vec<String> {
    header_value(headers, name)
        .map(|value| {
            value
                .split(',')
                .map(|token| token.trim().to_ascii_lowercase())
                .filter(|token| !token.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn response_body(response: &str) -> &str {
    response.split("\r\n\r\n").nth(1).unwrap_or("")
}

fn assert_security_headers_present(response: &str) {
    let headers = response_headers(response);
    assert_eq!(
        header_value(&headers, "x-content-type-options"),
        Some("nosniff"),
        "{response}"
    );
    assert_eq!(
        header_value(&headers, "x-frame-options"),
        Some("DENY"),
        "{response}"
    );
    assert_eq!(
        header_value(&headers, "cache-control"),
        Some("no-store"),
        "{response}"
    );
}

fn assert_no_security_headers(response: &str) {
    let headers = response_headers(response);
    for name in ["x-content-type-options", "x-frame-options", "cache-control"] {
        assert!(
            header_value(&headers, name).is_none(),
            "preflight must not carry {name}: {response}"
        );
    }
}

/// Historical parity: every non-allow-all response varies on `Origin`.
/// Allow-all responses always emit `Access-Control-Allow-Origin: *`, so they
/// never vary and must omit `Vary`.
fn assert_vary_origin(response: &str) {
    let headers = response_headers(response);
    assert_eq!(
        header_tokens(&headers, "vary"),
        vec!["origin"],
        "{response}"
    );
}

fn assert_no_vary(response: &str) {
    let headers = response_headers(response);
    assert!(
        header_value(&headers, "vary").is_none(),
        "allow-all response must omit Vary: {response}"
    );
}

/// Historical parity: router fallback/method responses are empty with no
/// application content-type. (The metrics-disabled 404 keeps its "Not found"
/// application payload; only the router-level representation is empty.)
fn assert_empty_fallback(response: &str, status_prefix: &str) {
    assert!(response.starts_with(status_prefix), "{response}");
    let headers = response_headers(response);
    assert!(
        header_value(&headers, "content-type").is_none(),
        "fallback must omit content-type: {response}"
    );
    assert_eq!(
        header_value(&headers, "content-length"),
        Some("0"),
        "{response}"
    );
    assert_eq!(response_body(response), "", "{response}");
}

#[test]
fn http_cors_vary_parity_contract() {
    // Default/no-origin configuration: ordinary, origin-bearing, and
    // fallback responses all carry `Vary: origin`.
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, http_addr, _grpc, _http) = start_server(&tmp);
    let health = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert_vary_origin(&health);
    let with_origin = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nConnection: close\r\n\r\n",
    );
    assert!(with_origin.starts_with("HTTP/1.1 200"), "{with_origin}");
    assert_vary_origin(&with_origin);
    let missing = http_response(
        http_addr,
        "GET /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert_vary_origin(&missing);
    stop_server(&mut child);
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(15)).success(),
        "server should exit normally"
    );

    // Configured-origin configuration: ordinary, preflight, and fallback
    // responses all carry `Vary: origin`, with or without a matching Origin.
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) =
        start_server_on_ports_with_http_config(&tmp, grpc_port, http_port, true, false);
    let health = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_vary_origin(&health);
    let matched = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nConnection: close\r\n\r\n",
    );
    assert!(
        matched.contains("access-control-allow-origin: https://example.com"),
        "{matched}"
    );
    assert_vary_origin(&matched);
    let preflight = http_response(
        http_addr,
        "OPTIONS /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nAccess-Control-Request-Method: GET\r\nConnection: close\r\n\r\n",
    );
    assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
    assert_vary_origin(&preflight);
    let missing = http_response(
        http_addr,
        "GET /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_vary_origin(&missing);
    stop_server(&mut child);
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(15)).success(),
        "server should exit normally"
    );

    // Allow-all configuration: ordinary and preflight responses omit `Vary`.
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) =
        start_server_on_ports_with_http_config(&tmp, grpc_port, http_port, false, true);
    let health = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://arbitrary.example\r\nConnection: close\r\n\r\n",
    );
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert_no_vary(&health);
    let preflight = http_response(
        http_addr,
        "OPTIONS /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://arbitrary.example\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
    );
    assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
    assert_no_vary(&preflight);
    let missing = http_response(
        http_addr,
        "GET /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_no_vary(&missing);
    stop_server(&mut child);
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(15)).success(),
        "server should exit normally"
    );
}

#[test]
fn http_fallback_representation_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, http_addr, _grpc, _http) = start_server(&tmp);

    let missing = http_response(
        http_addr,
        "GET /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_empty_fallback(&missing, "HTTP/1.1 404");
    assert_security_headers_present(&missing);

    let put_health = http_response(
        http_addr,
        "PUT /health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert_empty_fallback(&put_health, "HTTP/1.1 405");
    let put_headers = response_headers(&put_health);
    assert_eq!(
        header_value(&put_headers, "allow"),
        Some("GET, HEAD"),
        "{put_health}"
    );
    assert_security_headers_present(&put_health);

    let put_metrics = http_response(
        http_addr,
        "PUT /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert_empty_fallback(&put_metrics, "HTTP/1.1 405");
    let metrics_headers = response_headers(&put_metrics);
    assert_eq!(
        header_value(&metrics_headers, "allow"),
        Some("GET, HEAD"),
        "{put_metrics}"
    );
    assert_security_headers_present(&put_metrics);

    // The metrics-disabled 404 is an application payload, not a router
    // fallback: it keeps its text body and content-type.
    let disabled = http_response(
        http_addr,
        "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert!(disabled.starts_with("HTTP/1.1 404"), "{disabled}");
    let disabled_headers = response_headers(&disabled);
    assert_eq!(
        header_value(&disabled_headers, "content-type"),
        Some("text/plain; charset=utf-8"),
        "{disabled}"
    );
    assert_eq!(response_body(&disabled), "Not found", "{disabled}");

    stop_server(&mut child);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

#[test]
fn http_preflight_security_header_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let grpc_port = reserve_port();
    let http_port = reserve_port();
    let (mut child, http_addr) =
        start_server_on_ports_with_http_config(&tmp, grpc_port, http_port, true, false);

    // Preflight on a known route: 200, empty, Allow mirrors the GET routes,
    // CORS metadata present, ordinary security headers absent.
    let preflight = http_response(
        http_addr,
        "OPTIONS /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nAccess-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: content-type,authorization\r\nConnection: close\r\n\r\n",
    );
    assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
    assert_empty_fallback(&preflight, "HTTP/1.1 200");
    let preflight_headers = response_headers(&preflight);
    assert_eq!(
        header_value(&preflight_headers, "allow"),
        Some("GET, HEAD"),
        "{preflight}"
    );
    assert_no_security_headers(&preflight);

    // Preflight on an unknown path still short-circuits to 200 with no Allow.
    let unknown = http_response(
        http_addr,
        "OPTIONS /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.com\r\nAccess-Control-Request-Method: GET\r\nConnection: close\r\n\r\n",
    );
    assert!(unknown.starts_with("HTTP/1.1 200"), "{unknown}");
    assert_empty_fallback(&unknown, "HTTP/1.1 200");
    let unknown_headers = response_headers(&unknown);
    assert!(
        header_value(&unknown_headers, "allow").is_none(),
        "unknown-path preflight must omit Allow: {unknown}"
    );
    assert_no_security_headers(&unknown);

    // Ordinary responses keep the security headers.
    let health = http_response(
        http_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_security_headers_present(&health);

    stop_server(&mut child);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "server should exit normally: {status:?}");
}

#[test]
#[ignore = "runs for 10+ seconds; invoke explicitly with --ignored"]
fn server_exits_cleanly_on_signal() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, http_addr, grpc_port, http_port) = start_server(&tmp);

    std::thread::sleep(Duration::from_secs(2));

    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }

    let status = wait_for_exit(&mut child, Duration::from_secs(15));

    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.code(),
            Some(0),
            "server should exit normally (code 0) after SIGTERM, not via signal: {:?}",
            status.signal()
        );
    }

    // Wait briefly for PID file removal and lock release.
    std::thread::sleep(Duration::from_secs(1));

    // Start replacement on the SAME ports with the SAME state dir.
    let (mut replacement, _repl_addr) = start_server_on_ports(&tmp, grpc_port, http_port);
    assert!(
        check_health(http_addr),
        "replacement server should be healthy after singleton lock release"
    );

    #[cfg(unix)]
    unsafe {
        libc::kill(replacement.id() as i32, libc::SIGTERM);
    }
    let _ = wait_for_exit(&mut replacement, Duration::from_secs(15));

    drop(tmp);
}
