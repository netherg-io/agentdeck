//! Owner-authorized installation and configuration of the system Approver relay.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

const ADMIN: &str = include_str!("approver_relay/admin.py");
const RELAY: &str = include_str!("approver_relay/relay.py");
const CLIENT: &str = include_str!("approver_relay/approve-client.py");
const WRAPPER: &str = include_str!("approver_relay/agent-sudo");
const UNIT: &str = include_str!("../../../systemd/agent-approver-relay.service.in");
const UNIT_PATH: &str = "/etc/systemd/system/agent-approver-relay.service";
const WRAPPER_PATH: &str = "/usr/local/bin/agent-sudo";

#[derive(Debug, Clone, Deserialize)]
pub struct Host {
    pub name: String,
    pub endpoint: (String, String, u16),
    pub sudo_password_set: bool,
}

fn admin(request: Value) -> Result<Vec<Host>> {
    let input = serde_json::to_vec(&request)?;
    let mut child = Command::new("/usr/bin/pkexec")
        .args(["/usr/bin/python3", "-I", "-B", "-c", ADMIN])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Start Polkit for Approver settings")?;
    // pkexec may close stdin if authorization is cancelled.
    let write = child.stdin.take().unwrap().write_all(&input);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim();
        bail!(
            "{}",
            if message.is_empty() {
                "Approver settings authorization failed"
            } else {
                message
            }
        );
    }
    write?;
    serde_json::from_slice(&output.stdout).context("Invalid response from Approver settings helper")
}

pub fn installed() -> bool {
    Path::new(UNIT_PATH).exists()
}

pub(crate) fn reconcile(socket: Option<&Path>, home: &Path) -> Result<()> {
    if let Some(socket) = socket {
        admin(json!({
            "operation": "enable", "socket": socket,
            "unit": UNIT, "relay": RELAY, "client": CLIENT, "wrapper": WRAPPER,
        }))?;
    } else if installed() {
        admin(json!({"operation": "disable"}))?;
    }

    let launcher = home.join(".local/bin/agent-sudo");
    let legacy = home.join(".general/scripts/agent-sudo");
    let managed = Path::new(WRAPPER_PATH);
    let enable = socket.is_some();
    let (old, new) = if enable {
        (legacy.as_path(), managed)
    } else {
        (managed, legacy.as_path())
    };
    if std::fs::read_link(&launcher).is_ok_and(|p| p == old) {
        if !enable && !legacy.is_file() {
            std::fs::remove_file(launcher)?;
            return Ok(());
        }
        // Swap only the known legacy link, which would shadow the system launcher.
        let swap = launcher.with_extension(format!("agentdeck-{}", std::process::id()));
        std::os::unix::fs::symlink(new, &swap)?;
        if let Err(e) = std::fs::rename(&swap, &launcher) {
            let _ = std::fs::remove_file(swap);
            return Err(e.into());
        }
    }
    Ok(())
}

pub fn set_broker_socket(socket: &Path) -> Result<()> {
    if installed() {
        admin(json!({"operation": "broker", "socket": socket}))?;
    }
    Ok(())
}

pub fn hosts() -> Result<Vec<Host>> {
    admin(json!({"operation": "list"}))
}

/// An empty password disables password use even when the hosts file has a legacy password.
pub fn set_sudo_password(host: &Host, password: &str) -> Result<Vec<Host>> {
    admin(json!({
        "operation": "sudo-password", "name": host.name, "endpoint": host.endpoint,
        "password": password,
    }))
}
