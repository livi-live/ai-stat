//! Running the agent CLIs: finding them, talking to them, and making sure the
//! whole process tree is gone afterwards.
//!
//! No async runtime is used. We only ever wait on a handful of children, so
//! plain threads and channels are simpler and much smaller.

use crate::paths;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- PATH lookup

/// Find a command on `PATH`, like a shell would.
pub fn find_program(name: &str) -> Option<PathBuf> {
    find_in(name, &std::env::var_os("PATH")?, cfg!(windows))
}

fn find_in(name: &str, path: &OsStr, windows: bool) -> Option<PathBuf> {
    // npm also installs an extension-less shell script next to `claude.cmd`;
    // Windows cannot run it, so only these extensions count there.
    let extensions: &[&str] = if windows {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(path) {
        // Skip "" and "." style entries: never run a CLI from the current folder.
        if !dir.is_absolute() {
            continue;
        }
        for ext in extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

// ------------------------------------------------------------------- a launch

/// A CLI to run, with the environment that selects which account it uses.
#[derive(Clone, Debug)]
pub struct Launch {
    pub program: PathBuf,
    /// `Some` sets a variable for the child, `None` removes it.
    pub env: Vec<(&'static str, Option<OsString>)>,
}

impl Launch {
    fn command(&self, args: &[&str]) -> Command {
        // For `.cmd` and `.bat` files the standard library itself runs them
        // through cmd.exe, with the escaping that makes that safe.
        let mut command = Command::new(&self.program);
        command.args(args);
        // Never the current folder: a CLI would pick up that project's settings,
        // hooks and MCP servers, and Claude's `-p` skips the trust question.
        command.current_dir(paths::home());
        for (name, value) in &self.env {
            match value {
                Some(v) => command.env(name, v),
                None => command.env_remove(name),
            };
        }
        command
    }
}

// ------------------------------------------------------------- process trees

/// How long a CLI that has answered may take to exit by itself.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long to keep reading output once a command is over.
const DRAIN_LIMIT: Duration = Duration::from_millis(300);

/// A running child plus whatever is needed to kill its descendants.
///
/// The `Drop` implementation does the cleanup, so every return path (including
/// errors and panics) kills the tree. This is Rust's "RAII" pattern. The one
/// exception is a CLI that finished properly: see `release`.
struct Tree {
    child: Child,
    /// Set when the CLI succeeded, so helpers it left running are spared.
    release: bool,
    #[cfg(unix)]
    slot: Option<usize>,
    #[cfg(windows)]
    job: Option<windows::Job>,
}

impl Tree {
    fn spawn(mut command: Command) -> std::io::Result<Tree> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A new process group, so one signal reaches every descendant.
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Start frozen: it must be in the job before it can start anything
            // (a `.cmd` launcher starts `node` straight away).
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
        }
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let slot = unix::register(child.id());
        #[cfg(windows)]
        let job = windows::Job::containing(&child);
        #[cfg(windows)]
        if !windows::resume(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("could not start the process"));
        }
        Ok(Tree {
            child,
            release: false,
            #[cfg(unix)]
            slot,
            #[cfg(windows)]
            job,
        })
    }

    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Wait up to `limit` for the child to exit by itself.
    fn wait_for(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while !self.exited() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // After a clean exit, whatever the CLI started is left alone: it may be
        // saving a refreshed login or updating the CLI. A timeout or a failure
        // takes the whole tree down.
        let keep_helpers = self.release && self.exited();
        #[cfg(unix)]
        {
            if !keep_helpers {
                // Ask politely first, then force. Signalling an empty group is
                // harmless, and catches helpers that outlived the CLI itself.
                unix::signal_group(self.child.id(), libc::SIGTERM);
                if !self.wait_for(Duration::from_millis(500)) {
                    let _ = self.child.kill();
                }
                unix::signal_group(self.child.id(), libc::SIGKILL);
            }
            unix::unregister(self.slot);
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                if keep_helpers {
                    job.release();
                }
                // Otherwise closing the job kills every process in it.
            }
            if !keep_helpers {
                let _ = self.child.kill();
            }
        }
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
mod unix {
    //! Because children get their own process group, Ctrl-C in the terminal no
    //! longer reaches them. This forwards it.

    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Once;

    // A signal handler may only touch very simple things, so the group ids live
    // in a fixed array of atomics rather than a `Mutex<Vec<_>>`.
    static GROUPS: [AtomicI32; 64] = [const { AtomicI32::new(0) }; 64];

    pub fn signal_group(pid: u32, signal: i32) {
        // SAFETY: `kill` takes plain integers and has no memory effects here.
        // A negative id addresses a process group.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }

    extern "C" fn on_signal(signal: libc::c_int) {
        for group in &GROUPS {
            let pid = group.load(Ordering::SeqCst);
            if pid > 0 {
                signal_group(pid as u32, libc::SIGKILL);
            }
        }
        // SAFETY: both calls are async-signal-safe. Restoring the default and
        // re-raising makes the program end the normal way.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    pub fn register(pid: u32) -> Option<usize> {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: `on_signal` only uses async-signal-safe operations.
                unsafe {
                    // Leave signals that the caller chose to ignore (nohup).
                    if libc::signal(signal, handler) == libc::SIG_IGN {
                        libc::signal(signal, libc::SIG_IGN);
                    }
                }
            }
        });
        GROUPS.iter().position(|g| {
            g.compare_exchange(0, pid as i32, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        })
    }

    pub fn unregister(slot: Option<usize>) {
        if let Some(i) = slot {
            GROUPS[i].store(0, Ordering::SeqCst);
        }
    }
}

#[cfg(windows)]
mod windows {
    //! A Windows "job object" is a container for processes: children of a
    //! member join it automatically, and with KILL_ON_JOB_CLOSE they all die
    //! when the handle closes (even if we are killed with Ctrl-C).

    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// Let a process created with CREATE_SUSPENDED run. The standard library
    /// does not hand out its main thread, so look it up by process id.
    pub fn resume(pid: u32) -> bool {
        // SAFETY: `entry` is a local structure that carries its own size, and
        // every handle opened here is closed here.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..THREADENTRY32::default()
            };
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry);
            while more != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed |= ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
            resumed
        }
    }

    pub struct Job(HANDLE);

    impl Job {
        pub fn containing(child: &Child) -> Option<Job> {
            // SAFETY: null pointers are allowed here (default security, no name).
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Job(handle);
            let configured = job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
            // SAFETY: both handles are valid for the duration of the call.
            let assigned =
                unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
            (configured && assigned != 0).then_some(job)
        }

        /// Close the job and leave its processes running.
        pub fn release(self) {
            self.limit(0);
        }

        fn limit(&self, flags: u32) -> bool {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = flags;
            // SAFETY: the pointer is to a local structure whose exact size we
            // also pass.
            unsafe {
                SetInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of_val(&info) as u32,
                ) != 0
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is valid and owned only by this value.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

// -------------------------------------------------------- run and collect all

/// What a finished (or timed out) command printed.
#[derive(Default)]
pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// stdout and stderr together, for messages that may arrive on either.
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
            .trim()
            .to_string()
    }
}

/// The most of each of a CLI's output streams that is looked at. A runaway one
/// must not use up the memory; real replies are far smaller.
const MOST_OUTPUT: u64 = 8 << 20;

/// Read a pipe on its own thread. Draining both pipes at once matters: a child
/// blocks if one of them fills up while we are reading the other.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            let mut kept = (&mut pipe).take(MOST_OUTPUT);
            while let Ok(n @ 1..) = kept.read(&mut chunk) {
                if tx.send(chunk[..n].to_vec()).is_err() {
                    return;
                }
            }
            drop(tx);
            // The rest is thrown away, so that the CLI is not left blocked.
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        });
    }
    rx
}

/// What a drained pipe gave. A helper left running may hold it open, and may
/// keep writing to it, so reading stops at a deadline. Reader threads still
/// blocked then simply end with the program.
fn collect(rx: mpsc::Receiver<Vec<u8>>) -> String {
    let mut bytes = Vec::new();
    let deadline = Instant::now() + DRAIN_LIMIT;
    while let Ok(chunk) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        bytes.extend(chunk);
        if Instant::now() >= deadline {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The longest stretch without a newline kept by `Watch`, and how much of it
/// stays when it is cut.
const LONGEST_LINE: usize = 8192;
const OVERLAP: usize = 256;

/// Accepts a text or not. The flag says that more of its line is still to come.
pub type Says = fn(&str, bool) -> bool;

/// Looks through a stream, line by line, for lines that each of `says` accepts,
/// holding only a little of it.
struct Watch<const N: usize> {
    says: [Says; N],
    pending: Vec<u8>,
    /// Which of `says` has accepted a line.
    found: [bool; N],
}

impl<const N: usize> Watch<N> {
    fn feed(&mut self, chunk: &[u8]) {
        for piece in chunk.split_inclusive(|&b| b == b'\n') {
            if self.found == [true; N] {
                return;
            }
            self.pending.extend_from_slice(piece);
            let ended = piece.ends_with(b"\n");
            if ended || self.pending.len() > LONGEST_LINE {
                self.look(!ended);
                if ended {
                    self.pending.clear();
                } else {
                    let mut cut = self.pending.len().saturating_sub(OVERLAP);
                    // Digits at a cut may be the end of a longer number. Those
                    // that were whole have been looked at already.
                    while self.pending.get(cut).is_some_and(u8::is_ascii_digit) {
                        cut += 1;
                    }
                    self.pending.drain(..cut);
                }
            }
        }
    }

    /// Whether what is pending, or anything before it, was accepted.
    fn look(&mut self, more: bool) -> [bool; N] {
        let text = String::from_utf8_lossy(&self.pending);
        for (found, says) in self.found.iter_mut().zip(self.says) {
            *found |= says(&text, more);
        }
        self.found
    }
}

/// Read a pipe to its end on a thread, so that a full one never blocks the CLI.
/// The channel closes when the pipe does.
fn watch<const N: usize>(
    pipe: Option<impl Read + Send + 'static>,
    says: [Says; N],
) -> (Arc<Mutex<Watch<N>>>, mpsc::Receiver<()>) {
    let watch = Arc::new(Mutex::new(Watch {
        says,
        pending: Vec::new(),
        found: [false; N],
    }));
    let (tx, closed) = mpsc::channel::<()>();
    if let Some(mut pipe) = pipe {
        let watch = Arc::clone(&watch);
        thread::spawn(move || {
            let _open = tx;
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                let Ok(mut watch) = watch.lock() else { break };
                watch.feed(&chunk[..n]);
            }
        });
    }
    (watch, closed)
}

/// Run a command with no input, keeping whatever it printed before `timeout`.
pub fn run(launch: &Launch, args: &[&str], timeout: Duration) -> Output {
    let mut command = launch.command(args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut tree) = Tree::spawn(command) else {
        return Output::default();
    };
    let stdout = drain(tree.child.stdout.take());
    let stderr = drain(tree.child.stderr.take());
    let success = tree.wait_for(timeout) && tree.child.wait().is_ok_and(|s| s.success());
    tree.release = success;
    drop(tree);
    Output {
        success,
        stdout: collect(stdout),
        stderr: collect(stderr),
    }
}

// --------------------------------------------------------------- conversation

/// The writing half of a conversation.
pub struct Sender(Option<ChildStdin>);

impl Sender {
    pub fn send(&mut self, message: &serde_json::Value) {
        if let Some(stdin) = &mut self.0 {
            // A child that already exited gives a broken pipe; the read side
            // notices the exit, so the error needs no handling here.
            let _ = writeln!(stdin, "{message}").and_then(|()| stdin.flush());
        }
    }
}

/// Talk JSON lines with a CLI. `opening` is sent first; `on_message` sees every
/// JSON object the CLI prints and returns `Some` when it has what it needs.
/// The second value returned says, for each of `says`, whether it accepted a
/// line the CLI wrote to stderr.
///
/// `FnMut` (not `Fn`) lets the closure keep state between messages.
pub fn converse<T, const N: usize>(
    launch: &Launch,
    args: &[&str],
    timeout: Duration,
    opening: &serde_json::Value,
    says: [Says; N],
    mut on_message: impl FnMut(&serde_json::Value, &mut Sender) -> Option<T>,
) -> (Option<T>, [bool; N]) {
    let mut command = launch.command(args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut tree) = Tree::spawn(command) else {
        return (None, [false; N]);
    };
    let mut sender = Sender(tree.child.stdin.take());
    let Some(stdout) = tree.child.stdout.take() else {
        return (None, [false; N]);
    };
    let (errors, closed) = watch(tree.child.stderr.take(), says);

    let (tx, lines) = mpsc::channel();
    thread::spawn(move || {
        // `read_until` also returns a last line that has no newline.
        // The limit is on the whole stream, which bounds both a single line
        // and what can pile up unread.
        let mut reader = BufReader::new(stdout).take(MOST_OUTPUT);
        let mut line = Vec::new();
        while matches!(reader.read_until(b'\n', &mut line), Ok(1..)) {
            if tx.send(std::mem::take(&mut line)).is_err() {
                return;
            }
        }
        drop(tx);
        let _ = std::io::copy(&mut reader.into_inner(), &mut std::io::sink());
    });

    sender.send(opening);
    let deadline = Instant::now() + timeout;
    let result = loop {
        if Instant::now() >= deadline {
            break None;
        }
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let Ok(message) = serde_json::from_slice::<serde_json::Value>(&line) else {
                    continue;
                };
                if !message.is_object() {
                    continue;
                }
                if let Some(value) = on_message(&message, &mut sender) {
                    break Some(value);
                }
            }
            // Quiet and already exited: something else holds the pipe open.
            Err(RecvTimeoutError::Timeout) if tree.exited() => break None,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break None,
        }
    };
    drop(sender); // end of input asks the CLI to exit
    let grace = if result.is_some() {
        EXIT_GRACE
    } else {
        Duration::from_millis(300)
    };
    tree.wait_for(grace);
    // Still running after the grace period counts as a hang, and `Drop` kills it.
    tree.release = result.is_some();
    drop(tree);
    // A helper may hold the pipe open, so the wait for its end is limited.
    let _ = closed.recv_timeout(DRAIN_LIMIT);
    // Nothing more is waited for, so an unfinished line is now whole.
    let found = errors.lock().map_or([false; N], |mut w| w.look(false));
    (result, found)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::json;

    fn shell() -> Launch {
        Launch {
            program: "/bin/sh".into(),
            env: vec![("AI_STAT_TEST", Some("yes".into()))],
        }
    }

    #[test]
    fn finds_programs_on_path_only() {
        let path = OsStr::new("relative:/bin");
        assert_eq!(find_in("sh", path, false), Some("/bin/sh".into()));
        assert_eq!(find_in("no-such-program-xyz", path, false), None);
    }

    #[test]
    fn children_start_in_the_home_folder() {
        let out = run(&shell(), &["-c", "pwd -P"], Duration::from_secs(5));
        let home = std::fs::canonicalize(paths::home()).unwrap();
        assert_eq!(std::path::Path::new(out.stdout.trim()), home);
    }

    #[test]
    fn run_collects_output_and_applies_env() {
        let out = run(
            &shell(),
            &["-c", "echo $AI_STAT_TEST; echo oops >&2"],
            Duration::from_secs(5),
        );
        assert!(out.success);
        assert_eq!(out.combined(), "yes\n\noops");
    }

    #[test]
    fn timeout_kills_the_whole_tree() {
        let started = Instant::now();
        // The background sleep holds stdout open; it must be killed too.
        let out = run(
            &shell(),
            &["-c", "sleep 30 & echo $!; wait"],
            Duration::from_millis(300),
        );
        assert!(!out.success);
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = out.stdout.trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        // Gone, or a zombie waiting for init to collect it.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(
            state.is_empty() || state.contains(") Z") || state.contains(") X"),
            "{state}"
        );
    }

    /// A shell script that starts a helper which writes `marker` a second later.
    fn with_helper(marker: &std::path::Path, then: &str) -> String {
        format!(
            "(sleep 1; : > '{}') >/dev/null 2>&1 & {then}",
            marker.display()
        )
    }

    fn appears(file: &std::path::Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !file.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        file.exists()
    }

    #[test]
    fn a_clean_exit_leaves_helpers_running() {
        let dir = TempDir::new("helper-kept");
        let marker = dir.path().join("marker");
        let script = with_helper(&marker, "exit 0");
        assert!(run(&shell(), &["-c", &script], Duration::from_secs(5)).success);
        assert!(appears(&marker));
    }

    #[test]
    fn a_failure_takes_helpers_down() {
        let dir = TempDir::new("helper-killed");
        let marker = dir.path().join("marker");
        let script = with_helper(&marker, "exit 1");
        assert!(!run(&shell(), &["-c", &script], Duration::from_secs(5)).success);
        thread::sleep(Duration::from_secs(2));
        assert!(!marker.exists());
    }

    #[test]
    fn an_answered_conversation_leaves_helpers_running() {
        let dir = TempDir::new("helper-conversation");
        let marker = dir.path().join("marker");
        let script = with_helper(&marker, "read x; echo '{\"got\":1}'");
        let got = converse(
            &shell(),
            &["-c", &script],
            Duration::from_secs(5),
            &json!({}),
            [|_, _| false],
            |m, _| m.get("got").map(|_| ()),
        );
        assert_eq!(got.0, Some(()));
        assert!(appears(&marker));
    }

    #[test]
    fn a_helper_holding_the_pipes_does_not_delay_us() {
        let started = Instant::now();
        let out = run(
            &shell(),
            &["-c", "sleep 8 & echo done"],
            Duration::from_secs(20),
        );
        assert!(out.success);
        assert_eq!(out.stdout.trim(), "done");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn conversation_reads_a_final_line_without_newline() {
        let got = converse(
            &shell(),
            &["-c", "read x; echo noise; printf '{\"got\":1}'"],
            Duration::from_secs(5),
            &json!({"hello": 1}),
            [|_, _| false],
            |m, _| m.get("got").and_then(serde_json::Value::as_i64),
        );
        assert_eq!(got.0, Some(1));
    }

    #[test]
    fn output_past_the_limit_is_read_but_not_kept() {
        let script = "head -c 9000000 /dev/zero; head -c 9000000 /dev/zero >&2";
        let out = run(&shell(), &["-c", script], Duration::from_secs(20));
        assert!(out.success, "never blocked on a full pipe");
        assert_eq!(out.stdout.len() as u64, MOST_OUTPUT);
        assert_eq!(out.stderr.len() as u64, MOST_OUTPUT);

        // A line without end does not grow past the limit either.
        let got = converse(
            &shell(),
            &[
                "-c",
                "read x; head -c 9000000 /dev/zero; echo '{\"got\":1}'",
            ],
            Duration::from_secs(20),
            &json!({}),
            [|_, _| false],
            |m, _| m.get("got").map(|_| ()),
        );
        assert_eq!(got.0, None);
    }

    #[test]
    fn stderr_is_watched_without_being_kept() {
        let mut watch = Watch {
            says: [|text, _| text.contains("sign here")],
            pending: Vec::new(),
            found: [false],
        };
        for _ in 0..200 {
            watch.feed(&[b'x'; 8192]);
            assert!(watch.pending.len() <= LONGEST_LINE);
        }
        // Split between two reads, after a very long line.
        watch.feed(b"sign ");
        watch.feed(b"here\nand more\n");
        assert_eq!(watch.found, [true]);

        // Seen at the start of a flood far larger than a pipe holds.
        let script = "echo 'sign here' >&2; i=0; while [ $i -lt 20000 ]; do \
                      echo 'some longer warning text' >&2; i=$((i+1)); done; \
                      read x; echo '{\"got\":1}'";
        let got = converse(
            &shell(),
            &["-c", script],
            Duration::from_secs(20),
            &json!({}),
            [|text, _| text.contains("sign here")],
            |m, _| m.get("got").map(|_| ()),
        );
        assert_eq!(got, (Some(()), [true]));
    }

    #[test]
    fn a_cut_line_is_told_to_the_matcher_and_leaves_no_half_number() {
        // Accepts a number at either edge of what it is shown, as a matcher
        // that knew nothing of cuts would.
        let mut watch = Watch {
            says: [|text, more| text.starts_with("401") || (!more && text.ends_with("401"))],
            pending: Vec::new(),
            found: [false],
        };
        // Cut just after `401`, which the next read makes 4012.
        let mut line = vec![b'x'; LONGEST_LINE];
        line.extend_from_slice(b"401");
        watch.feed(&line);
        assert_eq!(watch.found, [false]);
        watch.feed(b"2\n");
        assert_eq!(watch.found, [false]);
        // What is kept of a long line would begin with the `401` of 2401.
        let mut line = vec![b'x'; LONGEST_LINE];
        line.extend_from_slice(b"2401");
        line.resize(LONGEST_LINE + 1 + OVERLAP, b'x');
        watch.feed(&line);
        watch.feed(b"\n");
        assert_eq!(watch.found, [false]);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    //! These run batch files, as npm-installed CLIs do.

    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::json;

    fn script(dir: &TempDir, name: &str, lines: &[&str]) -> Launch {
        dir.raw(name, &format!("@echo off\r\n{}\r\n", lines.join("\r\n")));
        Launch {
            program: dir.path().join(name),
            env: vec![("AI_STAT_TEST", Some("yes".into()))],
        }
    }

    /// A launcher that starts a helper, which writes `marker` some seconds
    /// later, and then runs `then`.
    fn with_helper(dir: &TempDir, then: &str) -> (Launch, PathBuf) {
        script(
            dir,
            "helper.cmd",
            &["ping -n 4 127.0.0.1 >nul", "echo x> \"%~dp0marker\""],
        );
        let start = "start \"\" /b cmd /d /c \"%~dp0helper.cmd\" <nul >nul 2>&1";
        let launch = script(dir, "main.cmd", &[start, then]);
        (launch, dir.path().join("marker"))
    }

    fn appears(file: &std::path::Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !file.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        file.exists()
    }

    #[test]
    fn runs_a_cmd_file_from_a_folder_with_spaces() {
        let dir = TempDir::new("cmd with spaces");
        let launch = script(&dir, "tool.cmd", &["echo %~1 %AI_STAT_TEST%", "cd"]);
        let out = run(&launch, &["hello"], Duration::from_secs(30));
        assert!(out.success, "{}", out.combined());
        let mut lines = out.stdout.lines();
        assert_eq!(lines.next(), Some("hello yes"));
        // Started in the home folder, not the current one.
        let cwd = paths::normalize(lines.next().unwrap().as_ref());
        assert_eq!(cwd, paths::normalize(&paths::home()));
    }

    #[test]
    fn talks_to_a_cmd_file() {
        let dir = TempDir::new("cmd-talk");
        let launch = script(&dir, "tool.cmd", &["set /p line=", "echo {\"got\":1}"]);
        let got = converse(
            &launch,
            &[],
            Duration::from_secs(30),
            &json!({"hello": 1}),
            [|_, _| false],
            |m, _| m.get("got").and_then(serde_json::Value::as_i64),
        );
        assert_eq!(got.0, Some(1));
    }

    #[test]
    fn a_timeout_kills_the_whole_tree() {
        let dir = TempDir::new("cmd-timeout");
        let (launch, marker) = with_helper(&dir, "ping -n 30 127.0.0.1 >nul");
        let started = Instant::now();
        assert!(!run(&launch, &[], Duration::from_secs(1)).success);
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_secs(6));
        assert!(!marker.exists());
    }

    #[test]
    fn a_clean_exit_leaves_helpers_running() {
        let dir = TempDir::new("cmd-kept");
        let (launch, marker) = with_helper(&dir, "exit /b 0");
        assert!(run(&launch, &[], Duration::from_secs(30)).success);
        assert!(appears(&marker));
    }

    #[test]
    fn prefers_exe_then_cmd_then_bat_and_skips_bare_scripts() {
        let dir = TempDir::new("cmd-find");
        let path = dir.path().as_os_str();
        dir.raw("tool", "");
        assert_eq!(find_in("tool", path, true), None);
        for name in ["tool.bat", "tool.cmd", "tool.exe"] {
            dir.raw(name, "");
            assert_eq!(find_in("tool", path, true), Some(dir.path().join(name)));
        }
    }
}

/// Windows setup, done once at startup; elsewhere there is nothing to do.
///
/// It lets the console understand the ANSI colour codes used for warnings, and
/// stops child processes from inheriting our own input and output. Without
/// that, a helper left running could keep a caller's pipe open after we exit.
pub fn prepare_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        use windows_sys::Win32::System::Console::{
            GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        // SAFETY: the calls take handles and a pointer to a local variable.
        // They fail harmlessly on a handle that does not apply.
        unsafe {
            for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0);
            }
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(out, &mut mode) != 0 {
                SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}
