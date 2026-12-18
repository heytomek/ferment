//! Find running processes without `ps`, `pkill` or `killall`, which minimal
//! Linux systems do not ship (procps and psmisc are optional there).

use anyhow::{Context as _, Result};

/// The ids of the processes that `killall <name>` (`full` false: the process
/// name) or `pkill -f <name>` (`full` true: `name` is a regular expression
/// matched against the whole command line) would signal, read from /proc.
/// This process is never included.
pub fn matching_pids(name: &str, full: bool) -> Result<Vec<i32>> {
    let pattern = full
        .then(|| regex::Regex::new(name))
        .transpose()
        .with_context(|| {
            format!("`{name}` is not a valid regular expression. Escape special characters such as `.` and `(` with `\\`")
        })?;
    let own = std::process::id() as i32;
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").context("read /proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|text| text.parse::<i32>().ok())
            .filter(|pid| *pid != own)
        else {
            continue;
        };
        // Kernel threads have an empty command line.
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let matched = match &pattern {
            Some(pattern) => {
                let line = String::from_utf8_lossy(cmdline.strip_suffix(b"\0").unwrap_or(&cmdline))
                    .replace('\0', " ");
                !line.is_empty() && pattern.is_match(&line)
            }
            None => {
                // psmisc's killall matches the name in `comm` (cut to 15
                // bytes by the kernel) or the basename of argv[0].
                let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
                let argv0 = cmdline.split(|byte| *byte == 0).next().unwrap_or_default();
                let base = argv0
                    .rsplit(|byte| *byte == b'/')
                    .next()
                    .unwrap_or_default();
                comm.trim_end() == name
                    || (name.len() > 15 && comm.trim_end().as_bytes() == &name.as_bytes()[..15])
                    || base == name.as_bytes()
            }
        };
        if matched {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// `killall <name>` / `pkill -f <name>` with SIGTERM. Returns whether any
/// process got the signal, which is the success status of both tools.
pub fn terminate(name: &str, full: bool) -> Result<bool> {
    let mut signalled = false;
    for pid in matching_pids(name, full)? {
        signalled |= rustix::process::Pid::from_raw(pid).is_some_and(|pid| {
            rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
        });
    }
    Ok(signalled)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn finds_and_terminates_by_name_and_command_line() {
        /// Kills the child even when an assertion fails, so no `sleep`
        /// outlives the test.
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Child(
            std::process::Command::new("sleep")
                .arg("4242.5")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id() as i32;
        // Until exec finishes, /proc shows the test's own command line.
        for _ in 0..500 {
            if std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| line.starts_with(b"sleep"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matching_pids("sleep", false).unwrap().contains(&pid));
        assert!(!matching_pids("slee", false).unwrap().contains(&pid));
        assert!(!matching_pids("4242", false).unwrap().contains(&pid));
        assert!(
            matching_pids(r"sleep 4242\.5$", true)
                .unwrap()
                .contains(&pid)
        );
        assert!(matching_pids("(", true).is_err());
        assert!(terminate(r"^sleep 4242\.5$", true).unwrap());
        let status = child.0.wait().unwrap();
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::TERM.as_raw())
        );
    }
}
