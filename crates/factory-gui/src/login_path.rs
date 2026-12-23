//! Finder and Dock start apps with launchd's minimal PATH, so local runners
//! would miss tools such as `claude` in ~/.local/bin or Homebrew.
#[cfg(unix)]
use std::time::{Duration, Instant};

const MARKER: &str = "__YOLOFORGE_PATH__";

/// Must run before any other thread starts, because it changes the process environment.
#[cfg(target_os = "macos")]
pub(crate) fn adopt() {
    if std::env::var_os("TERM").is_some() {
        return;
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
    match login_path(&shell, Duration::from_secs(5)) {
        Some(path) => std::env::set_var("PATH", path),
        None => eprintln!("Login-Shell-PATH nicht ermittelt; lokale Runner nutzen den PATH von macOS"),
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn login_path(shell: &std::ffi::OsStr, timeout: Duration) -> Option<String> {
    use std::{io::{ErrorKind, Read}, os::fd::AsRawFd, process::{Child, Command, Stdio}};
    const MAX_OUTPUT: usize = 1024 * 1024;
    // Always clean up, including successful queries and early I/O failures.
    struct Shell(Child);
    impl Drop for Shell {
        fn drop(&mut self) {
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut command = Command::new(shell);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = Shell(command
        .args(["-ilc", &format!("printf '{MARKER}%s{MARKER}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?);
    let mut stdout = child.0.stdout.take()?;
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return None;
    }
    // Nonblocking reads cannot hang on an inherited pipe. Unlike a temporary
    // file, the pipe also bounds disk use; cap the collected bytes in memory.
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let exited = child.0.try_wait().ok()?.is_some();
        match stdout.read(&mut buffer) {
            Ok(length) if length > 0 => {
                if output.len() + length > MAX_OUTPUT {
                    return None;
                }
                output.extend_from_slice(&buffer[..length]);
                continue;
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        if exited {
            return extract(&String::from_utf8_lossy(&output));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn extract(output: &str) -> Option<String> {
    let (_, rest) = output.split_once(MARKER)?;
    let (path, _) = rest.split_once(MARKER)?;
    (!path.is_empty()).then(|| path.to_owned())
}

#[test]
fn extract_ignores_shell_startup_output() {
    assert_eq!(extract(&format!("motd\n{MARKER}/a:/b{MARKER}\n")).as_deref(), Some("/a:/b"));
    assert_eq!(extract(&format!("{MARKER}{MARKER}")), None);
    assert_eq!(extract("no marker"), None);
}

#[cfg(unix)]
#[test]
fn login_path_reads_the_shell_path_and_gives_up_on_a_hanging_shell() {
    let dir = tempfile::tempdir().unwrap();
    let shell = |name: &str, body: &str| {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let ok = shell("ok", &format!("echo banner; printf '{MARKER}/opt/x:/usr/bin{MARKER}'"));
    assert_eq!(login_path(ok.as_os_str(), Duration::from_secs(5)).as_deref(), Some("/opt/x:/usr/bin"));
    let oversized = shell("oversized", &format!(
        "head -c 1100000 /dev/zero; printf '{MARKER}/opt/x{MARKER}'",
    ));
    assert_eq!(login_path(oversized.as_os_str(), Duration::from_secs(5)), None);
    let noisy = shell("noisy", &format!(
        "head -c 200000 /dev/zero; printf '\\377{MARKER}/opt/x{MARKER}'; (while :; do echo noise; sleep 0.02; done) & echo $! > '{0}/job'",
        dir.path().display(),
    ));
    let started = Instant::now();
    assert_eq!(login_path(noisy.as_os_str(), Duration::from_secs(5)).as_deref(), Some("/opt/x"));
    let job = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap().trim().parse::<i32>().unwrap();
    let gone = |pid| {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        // Linux container PID 1 may not reap orphaned zombies promptly.
        #[cfg(target_os = "linux")]
        if std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat.rsplit_once(") ").is_some_and(|(_, tail)| tail.starts_with('Z')))
        {
            return true;
        }
        false
    };
    let assert_stopped = |pid| {
        // Cleanup on assertion failure as well, so regressions cannot leak jobs.
        struct Cleanup(i32);
        impl Drop for Cleanup {
            fn drop(&mut self) { unsafe { libc::kill(self.0, libc::SIGKILL) }; }
        }
        let _cleanup = Cleanup(pid);
        let deadline = Instant::now() + Duration::from_secs(2);
        // Ask only once per pass: Linux may reap a zombie between the two lookups in gone().
        let mut stopped = gone(pid);
        while !stopped && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            stopped = gone(pid);
        }
        assert!(stopped, "login shell background process {pid} is still running");
    };
    assert_stopped(job("job"));
    let flood = shell("flood", &format!("yes & echo $! > '{}/flood-job'; wait", dir.path().display()));
    assert_eq!(login_path(flood.as_os_str(), Duration::from_secs(5)), None);
    assert_stopped(job("flood-job"));
    let hang = shell("hang", &format!("sleep 30 & echo $! > '{}/child'; wait", dir.path().display()));
    assert_eq!(login_path(hang.as_os_str(), Duration::from_secs(1)), None);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_stopped(job("child"));
}
