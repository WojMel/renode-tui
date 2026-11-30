//! Integration test against a real Renode server from the `renode/` submodule.
//!
//! Spawns `./renode/renode --server-mode --server-mode-port <port>`, then
//! exercises the Monitor/Logs surface of this crate: `exec-monitor`,
//! `term-resize`, and the raw `/monitor` + `/logs` streams.
//!
//! Requires a built Renode (`renode/output/bin/Release/Renode.dll`, or
//! `Debug`; run `renode/build.sh` if missing) and `dotnet` on `PATH`.
//! When the binary is missing (e.g. CI without the submodule built) the test
//! passes trivially instead of failing.
//!
//! Run with: `cargo test -p renode-ws-api-rs --test monitor_logs`
//!
//! Environment overrides:
//!
//! - `RENODE_BIN`: path to the `renode` launcher script.
//! - `RENODE_TEST_PORT`: fixed port instead of an ephemeral one.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use renode_ws_api_rs::{WsApiClient, open_logs, open_monitor};
use tokio::process::{Child, Command};

/// How long to wait for `dotnet Renode.dll` to start listening.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn renode_launcher() -> PathBuf {
    if let Some(bin) = std::env::var_os("RENODE_BIN") {
        return PathBuf::from(bin);
    }
    repo_root().join("renode").join("renode")
}

fn renode_built_dll() -> Option<PathBuf> {
    let root = repo_root().join("renode").join("output").join("bin");
    ["Release", "Debug"]
        .iter()
        .map(|profile| root.join(profile).join("Renode.dll"))
        .find(|path| path.is_file())
}

fn test_port() -> u16 {
    if let Ok(port) = std::env::var("RENODE_TEST_PORT") {
        return port.parse().expect("RENODE_TEST_PORT must be a u16");
    }
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("read back the ephemeral port")
        .port()
}

struct RenodeServer {
    child: Child,
    port: u16,
}

impl RenodeServer {
    fn base_url(&self) -> String {
        format!("ws://localhost:{}", self.port)
    }

    async fn wait_ready(&self) -> WsApiClient {
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            match WsApiClient::connect(&self.base_url(), "").await {
                Ok(client) => return client,
                Err(err) => {
                    if tokio::time::Instant::now() >= deadline {
                        panic!("Renode did not start listening in time: {err}");
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            }
        }
    }

    async fn shutdown(mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await;
    }
}

#[tokio::test]
async fn monitor_and_logs_against_real_renode() {
    let launcher = renode_launcher();
    if !launcher.is_file() {
        eprintln!("SKIP: Renode launcher not found at {}", launcher.display());
        return;
    }
    if renode_built_dll().is_none() {
        eprintln!(
            "SKIP: no Renode.dll under renode/output/bin/{{Release,Debug}}; run renode/build.sh"
        );
        return;
    }

    let port = test_port();
    let child = Command::new(&launcher)
        .arg("--server-mode")
        .arg("--server-mode-port")
        .arg(port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the Renode server");
    let server = RenodeServer { child, port };

    let client = server.wait_ready().await;
    assert!(client.is_connected(), "proxy session should be connected");

    // `exec-monitor` returns one output line per command.
    let lines = client
        .exec_monitor(&["machines".to_owned(), "help".to_owned()])
        .await
        .expect("exec-monitor should succeed");
    assert_eq!(lines.len(), 2, "one output line per command");

    // `term-resize` answers `"ok"` even with no terminals attached.
    client
        .resize_terminal("/monitor", 80, 24)
        .await
        .expect("term-resize should succeed");

    // Event fan-out is live from the moment we connect.
    let _events = client.subscribe_events();

    // Raw streaming endpoints accept connections both ways.
    let mut monitor = open_monitor(&server.base_url())
        .await
        .expect("open /monitor");
    let logs = open_logs(&server.base_url()).await.expect("open /logs");

    monitor.send_text("\n").await.expect("write to /monitor");
    // Best effort: the terminal may echo a prompt, but silence is fine too.
    let _ = tokio::time::timeout(Duration::from_secs(5), monitor.next_text()).await;

    // `clear` disposes server-side UART connections, but the proxy session
    // and the monitor/logs streams must survive it (the TUI reconnects
    // UART backends instead of dropping to the error screen).
    let _ = client.exec_monitor(&["clear".to_owned()]).await;
    assert!(client.is_connected(), "proxy session survives `clear`");
    monitor
        .send_text("\n")
        .await
        .expect("monitor stream survives `clear`");

    monitor.close().await.expect("close /monitor");
    logs.close().await.expect("close /logs");

    // Discovery actions used by the UART picker.
    let machines = client.get_machines().await.expect("get_machines");
    assert!(machines.is_empty(), "fresh server has no machines");
    assert!(
        client.get_uarts("no-such-machine").await.is_err(),
        "unknown machine reports failure"
    );

    client.close();
    server.shutdown().await;
}
