use std::{
    path::{
        Path,
        PathBuf,
    },
    process::{
        Command,
        Output,
    },
};

use anyhow::{
    Result,
    anyhow,
};
use serde_json::Value;
use tracing::debug;

/// Extract the niri PID from a socket name like `niri.wayland-1.11515.sock`.
fn socket_pid(path: &Path) -> Option<i32> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("niri.")?.strip_suffix(".sock")?;
    stem.rsplit('.').next()?.parse().ok()
}

fn pid_alive(pid: i32) -> bool {
    use nix::{
        errno::Errno,
        sys::signal::kill,
        unistd::Pid,
    };
    // Signal 0 only checks that the process exists. EPERM means it exists but
    // belongs to someone else, which still counts as alive.
    matches!(kill(Pid::from_raw(pid), None), Ok(()) | Err(Errno::EPERM))
}

/// A socket is usable if it exists and, when its name carries a PID, that
/// process is still running (a crashed niri can leave its socket file behind).
fn socket_usable(path: &Path) -> bool {
    path.exists() && socket_pid(path).is_none_or(pid_alive)
}

/// Find the socket of the running niri instance.
///
/// `NIRI_SOCKET` is used when it is valid. Long-lived processes (terminal
/// multiplexers, systemd services) keep the value from when they started, so
/// after niri restarts it can point to a socket that is gone. In that case we
/// scan `$XDG_RUNTIME_DIR` for a live `niri.*.sock`, preferring one for the
/// current `WAYLAND_DISPLAY`, then the most recently created.
fn resolve_socket() -> Option<PathBuf> {
    let from_env = std::env::var_os("NIRI_SOCKET").map(PathBuf::from);
    if let Some(path) = &from_env
        && socket_usable(path)
    {
        return None; // Leave the environment as it is.
    }

    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(dirs::runtime_dir)?;
    let display = std::env::var("WAYLAND_DISPLAY").ok();

    let mut candidates: Vec<(bool, std::time::SystemTime, PathBuf)> =
        std::fs::read_dir(&runtime_dir)
            .ok()?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| socket_pid(path).is_some() && socket_usable(path))
            .map(|path| {
                let matches_display = display.as_deref().is_some_and(|d| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&format!("niri.{d}.")))
                });
                let created = path
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (matches_display, created, path)
            })
            .collect();

    candidates.sort();
    let found = candidates.pop().map(|(_, _, path)| path)?;
    debug!(
        "NIRI_SOCKET {:?} is stale or unset, using {}",
        from_env,
        found.display()
    );
    Some(found)
}

/// Run `niri msg <args>`, pointing it at the live niri socket, and fail with
/// niri's own error message if the command does not succeed.
fn niri_msg(args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new("niri");
    cmd.arg("msg").args(args);
    if let Some(socket) = resolve_socket() {
        cmd.env("NIRI_SOCKET", socket);
    }

    let output = cmd
        .output()
        .map_err(|e| anyhow!("Failed to run `niri msg`: {}", e))?;

    if !output.status.success() {
        return Err(anyhow!(
            "`niri msg {}` failed ({}): {}\nIs niri running?",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(output)
}

fn query_layouts() -> Result<Value> {
    let output = niri_msg(&["--json", "keyboard-layouts"])?;
    serde_json::from_slice(&output.stdout)
        .map_err(|e| anyhow!("Invalid JSON from `niri msg keyboard-layouts`: {}", e))
}

/// Get available keyboard layouts from niri
pub fn get_layouts() -> Result<Vec<String>> {
    let json = query_layouts()?;
    let names = json["names"]
        .as_array()
        .ok_or_else(|| anyhow!("Invalid niri response"))?;

    Ok(names
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect())
}

/// Get current layout index
pub fn get_current_index() -> Result<u32> {
    let json = query_layouts()?;
    Ok(json["current_idx"].as_u64().unwrap_or(0) as u32)
}

/// Switch to target layout (cycles with keyboard-layout-next)
pub fn switch_to_layout(target: u32) -> Result<()> {
    let current = get_current_index()?;
    if current == target {
        return Ok(());
    }

    let layouts = get_layouts()?;
    let total = layouts.len() as u32;
    if total == 0 {
        return Err(anyhow!("niri reported no keyboard layouts"));
    }
    if target >= total {
        return Err(anyhow!(
            "Layout index {} is out of range (niri has {} layouts)",
            target,
            total
        ));
    }

    // Calculate shortest path (forward wrapping)
    let steps = (target + total - current) % total;

    for _ in 0..steps {
        niri_msg(&["action", "switch-layout", "next"])?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid_from_socket_name() {
        assert_eq!(
            socket_pid(Path::new("/run/user/1000/niri.wayland-1.11515.sock")),
            Some(11515)
        );
        assert_eq!(socket_pid(Path::new("/run/user/1000/wayland-1")), None);
        assert_eq!(socket_pid(Path::new("/run/user/1000/niri.sock")), None);
    }

    #[test]
    fn missing_socket_is_not_usable() {
        assert!(!socket_usable(Path::new("/nonexistent/niri.wayland-1.1.sock")));
    }
}
