//! Whether a process is still running.
//!
//! `kill -0` alone is not enough: it also succeeds for a zombie, a process
//! that has ended but was not yet reaped by its parent. Where nobody reaps
//! orphans (a container whose PID 1 is not an init, such as an act job
//! container running `tail -f /dev/null`), a killed orphan stays a zombie
//! for good and would look alive forever.

use std::process::{Command, Stdio};

/// True when `pid` exists and is not a zombie.
pub fn running(pid: u32) -> bool {
    let exists = Command::new("/bin/kill")
        .args(["-0", "--", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    exists && !zombie(pid)
}

/// True when `ps` says `pid` is a zombie. Unknown counts as not a zombie,
/// so a failing `ps` never makes a live process look ended.
fn zombie(pid: u32) -> bool {
    Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim_start()
                .starts_with('Z')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_runs() {
        assert!(running(std::process::id()));
    }

    #[test]
    fn an_unreaped_child_does_not_run() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        // Ended, not yet waited for: a zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !zombie(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "never became a zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!running(pid));
        child.wait().unwrap();
        assert!(!running(pid));
    }
}
