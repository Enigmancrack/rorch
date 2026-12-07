use std::io::Read;
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::process::CommandExt;

pub(crate) fn process_alive(pid: i64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks whether this positive pid exists.
        unsafe {
            libc::kill(pid, 0) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub(crate) fn process_matches(pid: u32, expected: &str) -> Result<bool> {
    if !process_alive(i64::from(pid)) {
        return Ok(false);
    }

    #[cfg(target_os = "linux")]
    let command = {
        let raw = match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(err).with_context(|| format!("read /proc/{pid}/cmdline"));
            }
        };
        let argv0 = raw.split(|byte| *byte == 0).next().unwrap_or_default();
        String::from_utf8_lossy(argv0).into_owned()
    };

    #[cfg(target_os = "macos")]
    let command = {
        let mut ps = Command::new("ps");
        ps.arg("-p").arg(pid.to_string()).args(["-o", "command="]);
        let output = run_bounded(ps, "inspect mcpfs process with ps", Duration::from_secs(5))?;
        if !output.status.success() {
            return Ok(false);
        }
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = expected;
        bail!(
            "managed process inspection is unsupported on {}",
            std::env::consts::OS
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return Ok(command == expected
        || command
            .strip_prefix(expected)
            .is_some_and(|tail| tail.starts_with(' ') || tail.starts_with('\t')));

    #[allow(unreachable_code)]
    Ok(false)
}

#[cfg(unix)]
pub(crate) fn signal_process_group(pid: u32, signal: i32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: both targets are derived from a positive child pid; kill only sends
    // the requested signal to that child and the dedicated group it created.
    unsafe {
        let direct = libc::kill(pid, signal) == 0;
        let group = libc::kill(-pid, signal) == 0;
        direct || group
    }
}

#[cfg(not(unix))]
pub(crate) fn signal_process_group(_pid: u32, _signal: i32) -> bool {
    false
}

pub(crate) fn mount_present(mountpoint: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/self/mountinfo")
            .context("read /proc/self/mountinfo to inspect mounts")?;
        let target = mountpoint.to_string_lossy();
        Ok(info.lines().any(|line| {
            line.split_whitespace()
                .nth(4)
                .is_some_and(|field| decode_mount_path(field) == target)
        }))
    }

    #[cfg(target_os = "macos")]
    {
        let output = run_bounded(
            Command::new("mount"),
            "inspect mounted filesystems with mount",
            Duration::from_secs(10),
        )?;
        ensure!(
            output.status.success(),
            "mount command failed while inspecting mounts"
        );
        let target = mountpoint.to_string_lossy();
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(macos_mount_target)
            .any(|field| decode_mount_path(field) == target))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = mountpoint;
        bail!(
            "mcpfs mount inspection is unsupported on {}",
            std::env::consts::OS
        );
    }
}

/// One capability the running OS has to provide before a mount can work.
pub(crate) struct Finding {
    pub label: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// The platform wing: the per-OS capabilities rorch needs at runtime.
///
/// It switches itself on for the OS the binary runs on, so a user never has to
/// opt in. `active` says the wing applies to this OS; `ready()` says every
/// capability it needs is actually present.
pub(crate) struct Wing {
    pub os: &'static str,
    pub active: bool,
    pub findings: Vec<Finding>,
}

impl Wing {
    pub(crate) fn ready(&self) -> bool {
        self.active && self.findings.iter().all(|finding| finding.ok)
    }

    pub(crate) fn report(&self) -> String {
        let parts: Vec<String> = self
            .findings
            .iter()
            .map(|finding| {
                format!(
                    "{} {} ({})",
                    finding.label,
                    if finding.ok { "ok" } else { "missing" },
                    finding.detail
                )
            })
            .collect();
        parts.join(" \u{b7} ")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(target_os = "linux")]
pub(crate) fn activate_wing() -> Wing {
    let fuse = Path::new("/dev/fuse").exists();
    let fusermount = find_in_path("fusermount3").or_else(|| find_in_path("fusermount"));
    Wing {
        os: "linux",
        active: true,
        findings: vec![
            Finding {
                label: "/dev/fuse",
                ok: fuse,
                detail: "/dev/fuse".into(),
            },
            Finding {
                label: "fusermount",
                ok: fusermount.is_some(),
                detail: fusermount
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "none".into()),
            },
        ],
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn activate_wing() -> Wing {
    let macfuse = Path::new("/Library/Filesystems/macfuse.fs").exists();
    let umount = find_in_path("umount").or_else(|| {
        Path::new("/sbin/umount")
            .exists()
            .then(|| PathBuf::from("/sbin/umount"))
    });
    Wing {
        os: "macos",
        active: true,
        findings: vec![
            Finding {
                label: "macFUSE",
                ok: macfuse,
                detail: "/Library/Filesystems/macfuse.fs".into(),
            },
            Finding {
                label: "umount",
                ok: umount.is_some(),
                detail: umount
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "none".into()),
            },
        ],
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn activate_wing() -> Wing {
    Wing {
        os: std::env::consts::OS,
        active: false,
        findings: Vec::new(),
    }
}

pub(crate) fn unmount_hint(mountpoint: &Path) -> String {
    if cfg!(target_os = "macos") {
        format!("umount -f {}", mountpoint.display())
    } else {
        format!("fusermount3 -uz -- {}", mountpoint.display())
    }
}

pub(crate) fn run_bounded(mut command: Command, label: &str, timeout: Duration) -> Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    command.process_group(0);

    let mut child = command.spawn().with_context(|| format!("start {label}"))?;
    let pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child, pid);
        bail!("{label} stdout pipe was not created");
    };
    let stdout_reader = match spawn_reader(stdout) {
        Ok(reader) => reader,
        Err(err) => {
            terminate_child(&mut child, pid);
            return Err(err).with_context(|| format!("read {label} stdout"));
        }
    };
    let Some(stderr) = child.stderr.take() else {
        terminate_child(&mut child, pid);
        let _ = stdout_reader.join();
        bail!("{label} stderr pipe was not created");
    };
    let stderr_reader = match spawn_reader(stderr) {
        Ok(reader) => reader,
        Err(err) => {
            terminate_child(&mut child, pid);
            let _ = stdout_reader.join();
            return Err(err).with_context(|| format!("read {label} stderr"));
        }
    };

    let deadline = crate::deadline::std_at(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                terminate_child(&mut child, pid);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                bail!("{label} timed out after {}s", timeout.as_secs());
            }
            Err(err) => {
                terminate_child(&mut child, pid);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(err).with_context(|| format!("wait for {label}"));
            }
        }
    };
    while !(stdout_reader.is_finished() && stderr_reader.is_finished())
        && std::time::Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    if !stdout_reader.is_finished() || !stderr_reader.is_finished() {
        let _ = kill_process_group(pid);
    }
    let (stdout, stdout_truncated) = join_reader(stdout_reader, label)?;
    let (stderr, stderr_truncated) = join_reader(stderr_reader, label)?;
    ensure!(
        !stdout_truncated && !stderr_truncated,
        "{label} output exceeded the 1 MiB limit"
    );
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

const COMMAND_OUTPUT_LIMIT: usize = 1024 * 1024;

type ReaderResult = std::io::Result<(Vec<u8>, bool)>;
type ReaderHandle = thread::JoinHandle<ReaderResult>;

fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::io::Result<ReaderHandle> {
    thread::Builder::new().spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0; 8192];
        let mut truncated = false;
        loop {
            let count = pipe.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let remaining = COMMAND_OUTPUT_LIMIT.saturating_sub(output.len());
            let keep = count.min(remaining);
            output.extend_from_slice(&buffer[..keep]);
            truncated |= keep < count;
        }
        Ok((output, truncated))
    })
}

fn join_reader(reader: ReaderHandle, label: &str) -> Result<(Vec<u8>, bool)> {
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("{label} output reader panicked"))?
        .with_context(|| format!("read {label} output"))
}

fn terminate_child(child: &mut std::process::Child, pid: u32) {
    let _ = signal_process_group(pid, libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn kill_process_group(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: this is the process group assigned to the command started above.
    unsafe { libc::kill(-pid, libc::SIGKILL) == 0 }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) -> bool {
    false
}

fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(any(target_os = "macos", test))]
fn macos_mount_target(line: &str) -> Option<&str> {
    let (_, rest) = line.rsplit_once(" on ")?;
    let (mountpoint, _) = rest.rsplit_once(" (")?;
    Some(mountpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_liveness_is_portable_and_rejects_invalid_pids() {
        assert!(process_alive(i64::from(std::process::id())));
        assert!(!process_alive(0));
        assert!(!process_alive(-1));
        assert!(!process_alive(i64::MAX));
    }

    #[test]
    fn mount_table_escapes_are_decoded() {
        assert_eq!(
            decode_mount_path("/Volumes/work\\040tree"),
            "/Volumes/work tree"
        );
    }

    #[test]
    fn macos_mount_output_is_parsed() {
        assert_eq!(
            macos_mount_target("/dev/disk3s1 on /Volumes/work (apfs, local)"),
            Some("/Volumes/work")
        );
        assert_eq!(macos_mount_target("not a mount entry"), None);
    }

    #[test]
    fn bounded_command_captures_output() {
        let mut command = Command::new("printf");
        command.arg("mounted");
        let output = run_bounded(command, "test command", Duration::from_secs(1)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"mounted");
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_terminates_a_timed_out_process_group() {
        let started = std::time::Instant::now();
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        let error = run_bounded(command, "test command", Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_closes_pipes_left_open_by_grandchildren() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & exit 0"]);
        let started = std::time::Instant::now();
        let output = run_bounded(command, "test command", Duration::from_secs(1)).unwrap();
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
