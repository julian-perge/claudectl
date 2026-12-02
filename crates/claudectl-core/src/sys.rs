//! Process and OS primitives whose implementation differs between Unix and
//! Windows. Everything else in the tree calls these instead of `libc` or `ps`,
//! so the platform split lives in one file.

/// One row of a process listing: what `ps -o pid=,tty=,%cpu=,rss=,command=`
/// prints on Unix.
#[derive(Debug, Clone, Default)]
pub struct ProcStat {
    pub pid: u32,
    pub ppid: u32,
    pub tty: String,
    pub cpu_percent: f32,
    pub rss_kb: f64,
    pub command: String,
}

/// The user's home directory. Windows has no `HOME` unless a Unix-like shell
/// set one, so `USERPROFILE` is the fallback there.
pub fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("USERPROFILE").filter(|v| !v.is_empty())
            } else {
                None
            }
        })
        .map(std::path::PathBuf::from)
}

/// Set `HOME` from `USERPROFILE` when it is missing. The tree reads `HOME` in
/// many places, so the binary calls this once at startup, before it starts any
/// thread, instead of changing every caller.
pub fn ensure_home_env() {
    #[cfg(windows)]
    if std::env::var_os("HOME").is_none_or(|v| v.is_empty()) {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            // SAFETY: the binary calls this first in `main`, before any other
            // thread exists, so no other code reads the environment at the
            // same time.
            unsafe { std::env::set_var("HOME", profile) };
        }
    }
}

/// The pid of this process's parent.
pub fn parent_pid() -> u32 {
    #[cfg(unix)]
    {
        (unsafe { libc::getppid() }) as u32
    }
    #[cfg(windows)]
    {
        parent_of(std::process::id()).unwrap_or(0)
    }
}

/// Does this pid exist?
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // `kill(pid, 0)` sends no signal. `EPERM` means the process exists but
        // belongs to another user, so it counts as alive.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        win::pid_alive(pid)
    }
}

/// Stop a process: a polite request first, then a forced stop.
pub fn kill_process(pid: u32) -> Result<(), String> {
    #[cfg(unix)]
    let (soft, hard): (Vec<String>, Vec<String>) =
        (vec![pid.to_string()], vec!["-9".into(), pid.to_string()]);
    #[cfg(unix)]
    let program = "kill";
    #[cfg(windows)]
    let (soft, hard): (Vec<String>, Vec<String>) = (
        vec!["/PID".into(), pid.to_string()],
        vec!["/F".into(), "/PID".into(), pid.to_string()],
    );
    #[cfg(windows)]
    let program = "taskkill";

    let output = std::process::Command::new(program)
        .args(&soft)
        .output()
        .map_err(|e| format!("Failed to run {program}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }

    let output = std::process::Command::new(program)
        .args(&hard)
        .output()
        .map_err(|e| format!("Failed to run {program}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Can a user run this file? On Windows any existing file counts, because
/// Windows decides that by extension, which the caller already picked.
pub fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        path.is_file()
    }
}

/// The names to try for a command called `name` in one directory. On Windows
/// a bare `claude` is `claude.exe` or `claude.cmd`, as listed in `PATHEXT`.
pub fn executable_names(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if std::path::Path::new(name).extension().is_some() {
            return vec![name.to_string()];
        }
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut names: Vec<String> = pathext
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| format!("{name}{}", e.to_ascii_lowercase()))
            .collect();
        names.push(name.to_string());
        names
    }
    #[cfg(not(windows))]
    {
        vec![name.to_string()]
    }
}

/// The first `name` on `PATH`, like `which`. Windows has no `which`, and
/// there `name` also matches `name.exe`, `name.cmd` and the other `PATHEXT`
/// forms.
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).find_map(|dir| {
        executable_names(name)
            .into_iter()
            .map(|n| dir.join(n))
            .find(|candidate| is_executable(candidate))
    })
}

/// A command that runs `script` with the platform's shell: `sh -c` on Unix,
/// `cmd /C` on Windows. Hooks and user commands in the config go through this.
pub fn shell_command(script: &str) -> std::process::Command {
    #[cfg(unix)]
    {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", script]);
        c
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        // `raw_arg` passes the script to cmd unchanged. The normal quoting
        // rules of `arg` add backslashes that cmd does not understand.
        c.arg("/C").raw_arg(script);
        c
    }
}

/// `arg` quoted as one word for the shell [`shell_command`] starts.
pub fn shell_quote(arg: &str) -> String {
    #[cfg(unix)]
    {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
    #[cfg(windows)]
    {
        format!("\"{}\"", arg.replace('"', "\"\""))
    }
}

/// Stop a process and every process it started. On Unix the caller must
/// have started it as the leader of its own process group.
pub fn kill_tree(pid: u32) {
    #[cfg(unix)]
    // SAFETY: plain syscall; a negative pid names the process group.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Fill `buf` from the OS's cryptographic random source: `/dev/urandom` on
/// Unix, `BCryptGenRandom` on Windows.
pub fn fill_random(buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        // read_exact, not read: a short read is possible.
        std::fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
        };
        let len = u32::try_from(buf.len()).map_err(std::io::Error::other)?;
        // SAFETY: `buf` is valid for `len` bytes; a null algorithm handle is
        // allowed with BCRYPT_USE_SYSTEM_PREFERRED_RNG.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                len,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "BCryptGenRandom failed with status {status:#x}"
            )))
        }
    }
}

/// The parent pid of `pid`, if the process exists.
pub fn parent_of(pid: u32) -> Option<u32> {
    process_info(pid).map(|(ppid, _, _)| ppid)
}

/// `(parent pid, executable name, full command line)` of one process.
pub fn process_info(pid: u32) -> Option<(u32, String, String)> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let line = s.trim();
        if line.is_empty() {
            return None;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let ppid = parts.next()?.trim().parse().ok()?;
        let comm = parts.next().unwrap_or("").trim().to_string();
        Some((ppid, comm.clone(), comm))
    }
    #[cfg(windows)]
    {
        let stats = win::snapshot(Some(&[pid]));
        stats
            .into_iter()
            .find(|p| p.pid == pid)
            .map(|p| (p.ppid, win::exe_name(&p.command), p.command))
    }
}

/// CPU, memory and command line for each pid that still exists. Windows only:
/// Unix callers ask `ps`, which also reports the tty.
#[cfg(windows)]
pub fn proc_stats(pids: &[u32]) -> Vec<ProcStat> {
    win::snapshot(Some(pids))
}

/// Every process on the machine. Windows only, for the same reason as
/// [`proc_stats`].
#[cfg(windows)]
pub fn all_processes() -> Vec<ProcStat> {
    win::snapshot(None)
}

/// Memory a new process could get, in MB. Windows only: Unix callers read
/// `vm_stat` or `/proc/meminfo` in `headroom.rs`.
#[cfg(windows)]
pub fn mem_available_mb() -> Option<u64> {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let bytes = sys.available_memory();
    (bytes > 0).then_some(bytes / (1024 * 1024))
}

/// Free space for the current user on the volume that holds `path`, in MB.
/// Windows only: Unix callers run `df` in `headroom.rs`.
#[cfg(windows)]
pub fn disk_free_mb(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    // The volume of the nearest existing ancestor, because the task's
    // worktree directory may not exist yet.
    let existing = path.ancestors().find(|p| p.exists())?;
    let wide: Vec<u16> = existing
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free: u64 = 0;
    // SAFETY: `wide` is NUL-terminated; the null pointers are optional outputs.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free / (1024 * 1024))
}

/// How busy all cores together are, from 0.0 (idle) to 1.0 (every core at
/// 100%), averaged since the previous call. Windows only, because Windows has
/// no load average. Unlike a load average it cannot pass 1.0.
#[cfg(windows)]
pub fn cpu_busy_fraction() -> Option<f64> {
    win::cpu_busy_fraction()
}

/// Runs `argv` with no console window and its output appended to `out_log`
/// and `err_log`, and starts it again 5 seconds after it exits. It never
/// returns, except with an error before the first start. Windows only: a Task
/// Scheduler task runs this, because Task Scheduler cannot hide a console
/// program's window, redirect its output, or restart it at once.
///
/// This process gives up its own console window first. The child is in a job
/// object that ends it when this process ends, so stopping the task also
/// stops the child.
#[cfg(windows)]
pub fn run_kept_alive(
    argv: &[String],
    out_log: &std::path::Path,
    err_log: &std::path::Path,
) -> std::io::Result<std::convert::Infallible> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Console::FreeConsole;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("no command to run"))?;
    for log in [out_log, err_log] {
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let open_log = |path: &std::path::Path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    };

    // SAFETY: plain Win32 calls. The job handle stays open for the life of
    // this process on purpose: closing it is what ends the child.
    let job = unsafe {
        FreeConsole();
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        );
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        job
    };

    loop {
        let started = std::process::Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(open_log(out_log)?)
            .stderr(open_log(err_log)?)
            .spawn();
        match started {
            Ok(mut child) => {
                // SAFETY: both handles are valid while `child` is alive.
                unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as _) };
                let _ = child.wait();
            }
            Err(e) => {
                if let Ok(mut log) = open_log(err_log) {
                    use std::io::Write;
                    let _ = writeln!(log, "claudectl agent-run: cannot start {program}: {e}");
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

/// A UDP socket on `0.0.0.0:port` with `SO_REUSEADDR` set, so other processes
/// that also set it can bind the same port. Windows only: Unix callers set
/// `SO_REUSEADDR` and `SO_REUSEPORT` with `libc` (`relay/lan.rs`).
#[cfg(windows)]
pub fn bind_udp_reusable(port: u16) -> std::io::Result<std::net::UdpSocket> {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, INVALID_SOCKET, IPPROTO_UDP, SO_REUSEADDR, SOCK_DGRAM, SOCKADDR, SOCKADDR_IN,
        SOL_SOCKET, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA, WSAGetLastError,
        WSASocketW, WSAStartup, bind, setsockopt,
    };
    let last_error = || std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() });
    // SAFETY: the socket is wrapped in a `UdpSocket` right after it is made,
    // so every later error path closes it on drop. The address is zeroed and
    // then filled, which is a valid `SOCKADDR_IN`.
    unsafe {
        // std starts Winsock only when it makes its first socket, and this
        // socket may be the first. Winsock counts the calls, so a second
        // start does no harm.
        let mut data: WSADATA = std::mem::zeroed();
        let rc = WSAStartup(0x0202, &mut data);
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        // The same flags std uses, so child processes do not inherit the socket.
        let raw = WSASocketW(
            AF_INET.into(),
            SOCK_DGRAM,
            IPPROTO_UDP,
            std::ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        );
        if raw == INVALID_SOCKET {
            return Err(last_error());
        }
        let socket = std::net::UdpSocket::from_raw_socket(raw as _);
        let on: i32 = 1;
        if setsockopt(
            raw,
            SOL_SOCKET,
            SO_REUSEADDR,
            std::ptr::addr_of!(on).cast(),
            std::mem::size_of_val(&on) as i32,
        ) != 0
        {
            return Err(last_error());
        }
        let mut addr: SOCKADDR_IN = std::mem::zeroed();
        addr.sin_family = AF_INET;
        addr.sin_port = port.to_be();
        if bind(
            raw,
            std::ptr::addr_of!(addr).cast::<SOCKADDR>(),
            std::mem::size_of_val(&addr) as i32,
        ) != 0
        {
            return Err(last_error());
        }
        Ok(socket)
    }
}

/// The value of the environment variable `name` in the running process `pid`,
/// or `None` when it is not set or the process cannot be read. Windows only.
#[cfg(windows)]
pub fn env_var_of(pid: u32, name: &str) -> Option<String> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
    );
    let prefix = format!("{name}=");
    sys.process(pid)?.environ().iter().find_map(|entry| {
        let entry = entry.to_string_lossy();
        // Windows variable names ignore case.
        let (head, value) = entry.split_at_checked(prefix.len())?;
        head.eq_ignore_ascii_case(&prefix)
            .then(|| value.to_string())
    })
}

#[cfg(windows)]
mod win {
    use super::ProcStat;
    use std::sync::{Mutex, OnceLock};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    /// One `System` for the life of the process. sysinfo computes CPU usage
    /// as the change since the previous refresh, so a fresh `System` on every
    /// call would always report 0%.
    fn system() -> &'static Mutex<System> {
        static SYS: OnceLock<Mutex<System>> = OnceLock::new();
        SYS.get_or_init(|| Mutex::new(System::new()))
    }

    pub fn snapshot(pids: Option<&[u32]>) -> Vec<ProcStat> {
        let kind = ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet);
        let Ok(mut sys) = system().lock() else {
            return Vec::new();
        };
        let wanted: Option<Vec<Pid>> = pids.map(|p| p.iter().map(|&p| Pid::from_u32(p)).collect());
        match &wanted {
            Some(list) => {
                sys.refresh_processes_specifics(ProcessesToUpdate::Some(list), true, kind)
            }
            None => sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind),
        };
        let mut out = Vec::new();
        for (pid, proc_) in sys.processes() {
            if let Some(list) = &wanted {
                if !list.contains(pid) {
                    continue;
                }
            }
            let cmd: Vec<String> = proc_
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
            let command = if cmd.is_empty() {
                proc_
                    .exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| proc_.name().to_string_lossy().into_owned())
            } else {
                cmd.join(" ")
            };
            out.push(ProcStat {
                pid: pid.as_u32(),
                ppid: proc_.parent().map(|p| p.as_u32()).unwrap_or(0),
                tty: "?".into(),
                // sysinfo, like `ps`, reports 100% for one full core, so the
                // value can pass 100 on a machine with several cores.
                cpu_percent: proc_.cpu_usage(),
                rss_kb: proc_.memory() as f64 / 1024.0,
                command,
            });
        }
        out
    }

    pub fn cpu_busy_fraction() -> Option<f64> {
        static PRIMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let mut sys = system().lock().ok()?;
        if !PRIMED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            // The first refresh has nothing to compare with and reports 0%.
            sys.refresh_cpu_usage();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        }
        sys.refresh_cpu_usage();
        Some((f64::from(sys.global_cpu_usage()) / 100.0).clamp(0.0, 1.0))
    }

    /// The executable's file name, without directories, from a command line.
    pub fn exe_name(command: &str) -> String {
        let first = command.split_whitespace().next().unwrap_or("");
        let first = first.trim_matches('"');
        std::path::Path::new(first)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| first.to_string())
    }

    pub fn pid_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain Win32 calls; the handle is closed on every path.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // A process of another user that we may not open still exists.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_pid_zero_is_not() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
    }

    #[test]
    fn this_process_has_a_parent() {
        assert_ne!(parent_pid(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_snapshot_of_this_process_has_its_command_line() {
        let stats = proc_stats(&[std::process::id()]);
        assert_eq!(stats.len(), 1);
        assert!(!stats[0].command.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn env_var_of_reads_a_variable_of_another_process() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 5 127.0.0.1 >NUL"])
            .env("CLAUDECTL_TEST_PANE", "7")
            .spawn()
            .unwrap();
        let pane = env_var_of(child.id(), "claudectl_test_pane");
        let missing = env_var_of(child.id(), "CLAUDECTL_TEST_NOT_SET");
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(pane.as_deref(), Some("7"));
        assert_eq!(missing, None);
    }

    #[cfg(windows)]
    #[test]
    fn cpu_busy_fraction_is_between_zero_and_one() {
        let busy = cpu_busy_fraction().unwrap();
        assert!((0.0..=1.0).contains(&busy), "{busy}");
    }
}
