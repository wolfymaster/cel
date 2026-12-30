use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Error;

const GIT_PROGRAM: &str = "git";
/// git's own default for `diff.renameLimit`; kept explicit so a user's config cannot change it.
const DEFAULT_RENAME_LIMIT: u32 = 1000;
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Generous because the typical non-git child is an LLM agent command.
const DEFAULT_PROCESS_TIMEOUT: Duration = Duration::from_secs(300);
/// Large enough for a name-status diff of a very large repository, small enough to stop a runaway
/// command (a `git log -p` by mistake) before it eats memory.
const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// How often a running child is checked against its deadline when no output arrives.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_CHUNK_BYTES: usize = 16 * 1024;
/// How much of the end of stderr a timeout or cap error carries, for diagnostics.
const STDERR_TAIL_BYTES: usize = 2048;
/// Prefix of every git environment override, all of which are dropped from the child.
const GIT_ENV_PREFIX: &[u8] = b"GIT_";

/// Appended to the ssh command of a run that uses the user's git configuration, so a missing key
/// or an unknown host fails at once instead of waiting on a prompt nobody can answer.
const SSH_BATCH_MODE: &str = "-o BatchMode=yes";
const SSH_PROGRAM: &str = "ssh";
const SSH_COMMAND_ENV: &str = "GIT_SSH_COMMAND";
const SSH_COMMAND_CONFIG: &str = "core.sshCommand";
/// Git never looks for hooks in a directory that does not exist, so no hook of the repository
/// runs for a command this crate starts.
const NO_HOOKS_PATH: &str = "core.hooksPath=/dev/null";
/// Makes git's credential machinery fail instead of asking, whatever helper the user configured.
const NO_CREDENTIAL_PROMPT: &str = "credential.interactive=never";
/// Where a program that always fails lives; tried in order. An absolute path, so the answer to a
/// password request never depends on `PATH` or the user's configuration.
const FAILING_PROGRAMS: [&str; 2] = ["/usr/bin/false", "/bin/false"];

const OP_READ_STDOUT: &str = "read stdout";
const OP_READ_STDERR: &str = "read stderr";
const OP_WAIT: &str = "wait";

/// A shared switch that stops a run in progress: the runner polls it, kills the child's process
/// group and fails with `Error::Cancelled`. Clones share one switch, and it stays set once
/// tripped. Equality is identity of the switch.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Trips the switch for every clone.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl PartialEq for CancelFlag {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CancelFlag {}

/// The one key a run offers over ssh, and where it remembers the hosts it met.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshIdentity {
    pub private_key: PathBuf,
    /// A host seen for the first time is added; one whose key changed is refused. Created when
    /// missing.
    pub known_hosts: PathBuf,
}

impl SshIdentity {
    /// The options as the shell git starts ssh with reads them. Keys of an agent are not offered, and
    /// no connection that was opened with another key is reused.
    fn options(&self) -> String {
        [
            path_option("IdentityFile", &self.private_key),
            path_option("UserKnownHostsFile", &self.known_hosts),
            "-o IdentitiesOnly=yes -o IdentityAgent=none -o ControlPath=none -o StrictHostKeyChecking=accept-new \
             -o LogLevel=ERROR"
                .to_owned(),
        ]
        .join(" ")
    }
}

/// `-o <name>="<path>"`, quoted for the shell. In the value ssh splits at spaces and reads `%` as the
/// start of a placeholder.
fn path_option(name: &str, path: &Path) -> String {
    let path = path.to_string_lossy().replace('%', "%%");
    format!("-o {}", shell_quoted(&format!("{name}=\"{path}\"")))
}

fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitConfig {
    /// The whole run, including draining stdout and stderr, must finish within this; otherwise
    /// the process is killed.
    pub timeout: Duration,
    /// Cap on captured stdout plus stderr; exceeding it kills the process.
    pub max_output_bytes: usize,
    /// Passed by `GitRenames` as `diff.renameLimit`: above this many added or deleted files git
    /// stops pairing renames, so fewer renames are reported (never wrong ones).
    pub rename_limit: u32,
    /// Lets git read the user's own configuration (credential helpers, `url.*.insteadOf`,
    /// `core.sshCommand`), which every other run ignores so results never depend on it. Meant for
    /// commands that talk to a remote. The run still never prompts: terminal prompts are off and
    /// ssh gets `-o BatchMode=yes` appended to the ssh command git would have used, so a remote
    /// that needs a password or a passphrase fails instead of hanging. Every askpass program
    /// (`GIT_ASKPASS`, `SSH_ASKPASS`, `core.askPass`) is replaced by one that fails, and git's
    /// credential prompt is off, so no graphical password dialog opens either.
    pub user_config: bool,
    /// Offers this key, and no other of an agent or the default ones, in a run with `user_config`. The
    /// messages of such a run are in English, so a refusal can be told from another failure.
    pub ssh_identity: Option<SshIdentity>,
    /// Stops the run when tripped, whatever the deadline says; see `CancelFlag`.
    pub cancel: Option<CancelFlag>,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_GIT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            rename_limit: DEFAULT_RENAME_LIMIT,
            user_config: false,
            ssh_identity: None,
            cancel: None,
        }
    }
}

impl GitConfig {
    fn process(&self) -> ProcessConfig {
        ProcessConfig { timeout: self.timeout, max_output_bytes: self.max_output_bytes }
    }
}

/// Deadline and output cap for a subprocess; see `run_process`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessConfig {
    /// The whole run, including feeding stdin and draining stdout and stderr, must finish within
    /// this; otherwise the process is killed.
    pub timeout: Duration,
    /// Cap on captured stdout plus stderr combined; exceeding it kills the process.
    pub max_output_bytes: usize,
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self { timeout: DEFAULT_PROCESS_TIMEOUT, max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES }
    }
}

impl ProcessConfig {
    /// Fails with `Error::InvalidConfig` for a zero timeout or a zero output cap, either of which
    /// would make every run fail.
    pub fn validate(&self) -> Result<(), Error> {
        if self.timeout.is_zero() {
            return Err(Error::InvalidConfig("timeout must be greater than zero".into()));
        }
        if self.max_output_bytes == 0 {
            return Err(Error::InvalidConfig("output cap must be greater than zero".into()));
        }
        Ok(())
    }
}

/// What a finished process left behind.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Exit status code; `None` when a signal ended the process.
    pub code: Option<i32>,
    /// Everything written to stdout; together with stderr it never exceeds the configured cap.
    pub stdout: Vec<u8>,
    /// Everything written to stderr; together with stdout it never exceeds the configured cap.
    pub stderr: Vec<u8>,
}

/// The one way this workspace runs git: `git -C <repo> <args>` with a deadline, a cap on output
/// and an environment that cannot redirect git elsewhere. Stdin is null. Returns stdout on exit
/// status 0 and `Error::GitFailed` (with stderr) otherwise. The child's whole process group is
/// killed and the child reaped before this returns, whatever the outcome.
pub fn run_git<S: AsRef<OsStr>>(repo: &Path, args: &[S], config: &GitConfig) -> Result<Vec<u8>, Error> {
    run_git_inner(repo, args, None, config)
}

/// `run_git` with `input` written to the child's stdin (for `cat-file --batch` and similar),
/// then closed. A child that exits without reading all of it is not an error by itself; any other
/// stdin write failure is `Error::StdinWrite`.
pub fn run_git_with_input<S: AsRef<OsStr>>(
    repo: &Path,
    args: &[S],
    input: &[u8],
    config: &GitConfig,
) -> Result<Vec<u8>, Error> {
    run_git_inner(repo, args, Some(input), config)
}

fn run_git_inner<S: AsRef<OsStr>>(
    repo: &Path,
    args: &[S],
    input: Option<&[u8]>,
    config: &GitConfig,
) -> Result<Vec<u8>, Error> {
    let output = run_git_raw(repo, args, input, config)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(Error::GitFailed {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

/// `run_git` for a command whose stdout matters even when it fails (`git push --porcelain` says
/// per ref what was refused): returns the output whatever the exit status. Same deadline, output
/// cap and hardening; only a run that could not finish is an error.
pub fn run_git_output<S: AsRef<OsStr>>(repo: &Path, args: &[S], config: &GitConfig) -> Result<ProcessOutput, Error> {
    let output = run_git_raw(repo, args, None, config)?;
    Ok(ProcessOutput { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
}

fn run_git_raw<S: AsRef<OsStr>>(
    repo: &Path,
    args: &[S],
    input: Option<&[u8]>,
    config: &GitConfig,
) -> Result<Finished, Error> {
    let process = config.process();
    process.validate()?;
    let askpass = if config.user_config { Some(failing_program()?) } else { None };
    let mut command = git_command(repo, args, askpass);
    let cancel = config.cancel.as_ref();
    if config.user_config {
        let mut ssh = ssh_command(repo, &process, cancel).map_err(|e| e.into_git_error(&process))?;
        if let Some(identity) = &config.ssh_identity {
            ssh = format!("{ssh} {}", identity.options());
            command.env("LC_ALL", "C");
        }
        command.env(SSH_COMMAND_ENV, ssh);
    }
    run_command(command, input, &process, cancel).map_err(|e| e.into_git_error(&process))
}

/// The program that answers every password request with a failure; see `FAILING_PROGRAMS`.
fn failing_program() -> Result<&'static Path, Error> {
    FAILING_PROGRAMS.iter().map(Path::new).find(|path| path.exists()).ok_or_else(|| {
        Error::GitSpawn(io::Error::new(ErrorKind::NotFound, "no program that always fails, to answer password prompts"))
    })
}

/// `git -C <repo> <args>` with the hardening every run gets. `askpass` is `Some` for a run that
/// reads the user's git configuration (and so might be asked for a password by a helper, a GUI
/// askpass or ssh): such a run also gets `credential.interactive=never` and `askpass` as every
/// askpass program, so a prompt fails at once instead of opening a window nobody can answer.
fn git_command<S: AsRef<OsStr>>(repo: &Path, args: &[S], askpass: Option<&Path>) -> Command {
    let mut command = Command::new(GIT_PROGRAM);
    command.arg("-C").arg(repo).args(["-c", "core.fsmonitor=false", "-c", NO_HOOKS_PATH]);
    if askpass.is_some() {
        command.args(["-c", NO_CREDENTIAL_PROMPT]);
    }
    command.args(args);
    isolate(&mut command, std::env::vars_os().map(|(name, _)| name), askpass.is_some());
    if let Some(askpass) = askpass {
        command.env("GIT_ASKPASS", askpass).env("SSH_ASKPASS", askpass).env("SSH_ASKPASS_REQUIRE", "never");
    }
    command
}

/// Runs a non-git program with an optional working directory and optional stdin, under
/// `config`'s deadline and output cap. The environment is inherited as is: `GIT_*` variables are
/// passed through on purpose (the program is not git) and `cwd` is not validated. Returns the
/// output whatever the exit status; the caller decides what a non-zero code means. Fails with
/// `Error::InvalidConfig`, `ProcessSpawn`, `ProcessIo`, `ProcessTimeout`, `ProcessOutputTooLarge`
/// or `StdinWrite`. A broken stdin pipe because the child exited early is not an error. The
/// child's whole process group is killed and the child reaped before this returns.
pub fn run_process<S: AsRef<OsStr>>(
    program: &OsStr,
    args: &[S],
    cwd: Option<&Path>,
    input: Option<&[u8]>,
    config: &ProcessConfig,
) -> Result<ProcessOutput, Error> {
    config.validate()?;
    let mut command = Command::new(program);
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let name = program.to_string_lossy().into_owned();
    let finished = run_command(command, input, config, None).map_err(|e| e.into_process_error(name, config))?;
    Ok(ProcessOutput { code: finished.status.code(), stdout: finished.stdout, stderr: finished.stderr })
}

/// Drops every inherited `GIT_*` variable (repository, index, object store and config overrides
/// among them) and pins the ones that keep git deterministic and non-interactive. Unless
/// `user_config`, the system and global configuration files are pinned away too. `inherited`
/// names the parent's variables; taking it as input keeps the function testable.
fn isolate(command: &mut Command, inherited: impl Iterator<Item = OsString>, user_config: bool) {
    for name in inherited.filter(|name| name.as_encoded_bytes().starts_with(GIT_ENV_PREFIX)) {
        command.env_remove(name);
    }
    command.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    if !user_config {
        command.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
}

/// The ssh command a run with the user's configuration gets: the one git would have used (the
/// `GIT_SSH_COMMAND` variable beats `core.sshCommand`, as in git), else plain `ssh`, with batch
/// mode appended.
fn batch_ssh_command(from_env: Option<&str>, from_config: Option<&str>) -> String {
    let base = [from_env, from_config].into_iter().flatten().find(|c| !c.trim().is_empty()).unwrap_or(SSH_PROGRAM);
    format!("{base} {SSH_BATCH_MODE}")
}

/// `batch_ssh_command` for `repo`, reading the configured command through git itself so every
/// config file and include is honoured.
fn ssh_command(repo: &Path, config: &ProcessConfig, cancel: Option<&CancelFlag>) -> Result<String, RunError> {
    let from_env = std::env::var(SSH_COMMAND_ENV).ok();
    let mut command = Command::new(GIT_PROGRAM);
    command.arg("-C").arg(repo).args(["config", "--get", SSH_COMMAND_CONFIG]);
    isolate(&mut command, std::env::vars_os().map(|(name, _)| name), true);
    let found = run_command(command, None, config, cancel)?;
    // Exit code 1 is git's "not set".
    let from_config = found.status.success().then(|| String::from_utf8_lossy(&found.stdout).trim().to_owned());
    Ok(batch_ssh_command(from_env.as_deref(), from_config.as_deref()))
}

/// Kills the child's whole process group and reaps the child when dropped, so no error path
/// leaves a zombie, a runaway, or grandchildren holding the pipes open.
struct ChildGuard(Child);

impl ChildGuard {
    /// Puts the child in its own process group, so the guard can signal it and everything it
    /// spawned without touching our own group.
    fn prepare(command: &mut Command) {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(command, 0);
        #[cfg(not(unix))]
        let _ = command;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Signalling the group while the child is still unreaped keeps its pid from being
        // reused. A grandchild that outlives the child can still be signalled after the child was
        // reaped (by `try_wait` in the run loop); then the group id could in theory belong to an
        // unrelated process group by now. The window is the time between reaping and this drop
        // and needs the kernel to wrap its pid space in it, so it is accepted. Killing the group
        // also ends a credential-cache daemon the fetch started; git starts it again when needed.
        // Every call below fails only when the target already exited, which is the state we want;
        // there is nothing further to clean up.
        #[cfg(unix)]
        if let Some(pgid) = rustix::process::Pid::from_raw(self.0.id().cast_signed()) {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

impl Stream {
    fn read_operation(self) -> &'static str {
        match self {
            Self::Out => OP_READ_STDOUT,
            Self::Err => OP_READ_STDERR,
        }
    }
}

enum Message {
    Data(Stream, Vec<u8>),
    Closed,
    ReadFailed(Stream, io::Error),
    /// The writer thread is done; a broken pipe already counts as success.
    StdinDone(io::Result<()>),
}

/// Why `run_command` gave up; mapped to a git or process `Error` at the public edge.
#[derive(Debug)]
enum RunError {
    /// The process or one of our helper threads could not be created.
    Spawn(io::Error),
    Io {
        operation: &'static str,
        source: io::Error,
    },
    Timeout {
        stderr_tail: String,
    },
    OutputTooLarge {
        stderr_tail: String,
    },
    StdinWrite(io::Error),
    Cancelled,
}

impl RunError {
    fn into_git_error(self, config: &ProcessConfig) -> Error {
        match self {
            Self::Spawn(e) => Error::GitSpawn(e),
            Self::Io { operation, source } => Error::GitIo { operation, source },
            Self::Timeout { stderr_tail } => Error::GitTimeout { timeout: config.timeout, stderr_tail },
            Self::OutputTooLarge { stderr_tail } => {
                Error::GitOutputTooLarge { limit: config.max_output_bytes, stderr_tail }
            }
            Self::StdinWrite(source) => Error::StdinWrite { program: GIT_PROGRAM.into(), source },
            Self::Cancelled => Error::Cancelled { program: GIT_PROGRAM.into() },
        }
    }

    fn into_process_error(self, program: String, config: &ProcessConfig) -> Error {
        match self {
            Self::Spawn(source) => Error::ProcessSpawn { program, source },
            Self::Io { operation, source } => Error::ProcessIo { program, operation, source },
            Self::Timeout { stderr_tail } => Error::ProcessTimeout { program, timeout: config.timeout, stderr_tail },
            Self::OutputTooLarge { stderr_tail } => {
                Error::ProcessOutputTooLarge { program, limit: config.max_output_bytes, stderr_tail }
            }
            Self::StdinWrite(source) => Error::StdinWrite { program, source },
            Self::Cancelled => Error::Cancelled { program },
        }
    }
}

fn stderr_tail(stderr: &[u8]) -> String {
    let tail = &stderr[stderr.len().saturating_sub(STDERR_TAIL_BYTES)..];
    String::from_utf8_lossy(tail).trim().to_string()
}

fn spawn_reader(mut pipe: impl Read + Send + 'static, stream: Stream, tx: Sender<Message>) -> Result<(), RunError> {
    thread::Builder::new()
        .name("cel-extract-reader".into())
        .spawn(move || {
            let mut chunk = vec![0; READ_CHUNK_BYTES];
            loop {
                let message = match pipe.read(&mut chunk) {
                    Ok(0) => Message::Closed,
                    Ok(n) => Message::Data(stream, chunk[..n].to_vec()),
                    Err(e) => Message::ReadFailed(stream, e),
                };
                let last = !matches!(message, Message::Data(..));
                // A send fails once the caller gave up (timeout, cap); the thread then just ends.
                if tx.send(message).is_err() || last {
                    return;
                }
            }
        })
        .map(|_| ())
        .map_err(RunError::Spawn)
}

/// Feeds `input` to the child from its own thread, so a child that fills its stdout pipe before
/// reading all of stdin cannot deadlock us, and always reports completion so the caller cannot
/// miss a write error. Dropping the pipe at the end closes stdin.
fn spawn_writer(mut pipe: ChildStdin, input: Vec<u8>, tx: Sender<Message>) -> Result<(), RunError> {
    thread::Builder::new()
        .name("cel-extract-writer".into())
        .spawn(move || {
            let result = match pipe.write_all(&input) {
                // A child that exited early closes the pipe; its exit status reports that.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
                other => other,
            };
            drop(pipe);
            // A send fails once the caller gave up (timeout, cap); nobody needs the result then.
            let _ = tx.send(Message::StdinDone(result));
        })
        .map(|_| ())
        .map_err(RunError::Spawn)
}

#[derive(Debug)]
struct Finished {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs `command` to completion within `config.timeout`, capturing output up to
/// `config.max_output_bytes`. Stdin is null unless `input` is given. The deadline covers feeding
/// stdin and draining the pipes too: a grandchild that inherited them and outlives the child
/// cannot hold the call open, and is killed with the rest of the process group on return. A
/// tripped `cancel` ends the run within one `POLL_INTERVAL`, the same way.
fn run_command(
    mut command: Command,
    input: Option<&[u8]>,
    config: &ProcessConfig,
    cancel: Option<&CancelFlag>,
) -> Result<Finished, RunError> {
    let deadline = Instant::now() + config.timeout;
    let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
    command.stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
    ChildGuard::prepare(&mut command);
    let mut child = command.spawn().map_err(RunError::Spawn)?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut child = ChildGuard(child);
    let (tx, rx) = mpsc::channel();
    let mut open_streams = 0;
    if let Some(pipe) = stdout {
        spawn_reader(pipe, Stream::Out, tx.clone())?;
        open_streams += 1;
    }
    if let Some(pipe) = stderr {
        spawn_reader(pipe, Stream::Err, tx.clone())?;
        open_streams += 1;
    }
    let mut stdin_pending = false;
    if let (Some(pipe), Some(input)) = (stdin, input) {
        spawn_writer(pipe, input.to_vec(), tx.clone())?;
        stdin_pending = true;
    }
    drop(tx);

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut status = None;
    while status.is_none() || open_streams > 0 || stdin_pending {
        if cancel.is_some_and(CancelFlag::is_cancelled) {
            return Err(RunError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RunError::Timeout { stderr_tail: stderr_tail(&err) });
        }
        match rx.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(Message::Data(stream, bytes)) => {
                match stream {
                    Stream::Out => out.extend_from_slice(&bytes),
                    Stream::Err => err.extend_from_slice(&bytes),
                }
                if out.len() + err.len() > config.max_output_bytes {
                    return Err(RunError::OutputTooLarge { stderr_tail: stderr_tail(&err) });
                }
            }
            Ok(Message::Closed) => open_streams -= 1,
            Ok(Message::ReadFailed(stream, source)) => {
                return Err(RunError::Io { operation: stream.read_operation(), source });
            }
            Ok(Message::StdinDone(result)) => {
                result.map_err(RunError::StdinWrite)?;
                stdin_pending = false;
            }
            Err(RecvTimeoutError::Timeout) => {}
            // Every helper thread has ended and reported; only the exit status is outstanding.
            Err(RecvTimeoutError::Disconnected) => {
                open_streams = 0;
                stdin_pending = false;
            }
        }
        if status.is_none() {
            status = child.0.try_wait().map_err(|source| RunError::Io { operation: OP_WAIT, source })?;
        }
    }
    // The loop only ends once the status is known; this guards the invariant instead of unwrapping.
    let Some(status) = status else {
        return Err(RunError::Timeout { stderr_tail: stderr_tail(&err) });
    };
    Ok(Finished { status, stdout: out, stderr: err })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn quick(timeout_ms: u64, max_output_bytes: usize) -> ProcessConfig {
        ProcessConfig { timeout: Duration::from_millis(timeout_ms), max_output_bytes }
    }

    fn quick_git(timeout_ms: u64, max_output_bytes: usize) -> GitConfig {
        GitConfig { timeout: Duration::from_millis(timeout_ms), max_output_bytes, ..GitConfig::default() }
    }

    fn run(command: Command, input: Option<&[u8]>, config: &ProcessConfig) -> Result<Finished, RunError> {
        run_command(command, input, config, None)
    }

    #[test]
    fn test_run_command_captures_both_streams() {
        let got = run(sh("echo out; echo err >&2; exit 3"), None, &quick(10_000, 1024)).unwrap();
        assert_eq!((got.status.code(), got.stdout, got.stderr), (Some(3), b"out\n".to_vec(), b"err\n".to_vec()));
    }

    #[test]
    fn test_run_command_kills_a_slow_process() {
        let started = Instant::now();
        let err = run(sh("sleep 30"), None, &quick(100, 1024)).unwrap_err();
        assert!(matches!(err, RunError::Timeout { .. }), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn test_run_command_deadline_covers_a_grandchild_holding_the_pipe() {
        // The shell exits at once, but the background sleep keeps stdout open.
        let started = Instant::now();
        let err = run(sh("sleep 3 & echo hi"), None, &quick(200, 1024)).unwrap_err();
        assert!(matches!(err, RunError::Timeout { .. }), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn test_run_command_caps_output() {
        let err = run(sh("head -c 100000 /dev/zero"), None, &quick(10_000, 1000)).unwrap_err();
        assert!(matches!(err, RunError::OutputTooLarge { .. }), "{err:?}");
        let ok = run(sh("head -c 1000 /dev/zero"), None, &quick(10_000, 1000)).unwrap();
        assert_eq!(ok.stdout.len(), 1000);
    }

    #[test]
    fn test_run_command_reports_a_missing_program() {
        let err = run(Command::new("/definitely/not/a/program"), None, &quick(1000, 10)).unwrap_err();
        assert!(matches!(err, RunError::Spawn(_)), "{err:?}");
    }

    #[test]
    fn test_isolate_removes_git_overrides_and_pins_settings() {
        let mut command = Command::new("env");
        command
            .env("GIT_DIR", "/bogus")
            .env("GIT_WORK_TREE", "/bogus")
            .env("GIT_CONFIG_GLOBAL", "/bogus")
            .env("KEEP_ME", "1");
        let inherited = ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_CONFIG_GLOBAL", "KEEP_ME", "PATH"];
        isolate(&mut command, inherited.iter().map(OsString::from), false);
        let got = run(command, None, &quick(10_000, 1 << 20)).unwrap();
        let text = String::from_utf8(got.stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for gone in ["GIT_DIR=", "GIT_WORK_TREE=", "GIT_OBJECT_DIRECTORY="] {
            assert!(!lines.iter().any(|l| l.starts_with(gone)), "{gone} leaked: {text}");
        }
        for pinned in [
            "GIT_TERMINAL_PROMPT=0",
            "GIT_OPTIONAL_LOCKS=0",
            "GIT_CONFIG_NOSYSTEM=1",
            "GIT_CONFIG_GLOBAL=/dev/null",
            "KEEP_ME=1",
        ] {
            assert!(lines.contains(&pinned), "{pinned} missing: {text}");
        }
    }

    #[test]
    fn test_run_git_returns_stdout_and_typed_failures() {
        let dir = tempfile::tempdir().unwrap();
        let config = GitConfig::default();
        run_git(dir.path(), &["init", "-q"], &config).unwrap();
        let git_dir = run_git(dir.path(), &["rev-parse", "--git-dir"], &config).unwrap();
        assert_eq!(git_dir, b".git\n");
        let err = run_git(dir.path(), &["rev-parse", "--verify", "nope"], &config).unwrap_err();
        assert!(matches!(err, Error::GitFailed { code: Some(128), .. }), "{err}");
    }

    #[test]
    fn test_run_git_output_cap_applies() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"], &GitConfig::default()).unwrap();
        let err = run_git(dir.path(), &["rev-parse", "--git-dir"], &quick_git(10_000, 2)).unwrap_err();
        assert!(matches!(err, Error::GitOutputTooLarge { .. }), "{err}");
    }

    fn text(
        program: &str,
        args: &[&str],
        input: Option<&[u8]>,
        config: &ProcessConfig,
    ) -> Result<ProcessOutput, Error> {
        run_process(OsStr::new(program), args, None, input, config)
    }

    #[test]
    fn test_process_config_validate_rejects_zero_values() {
        assert!(ProcessConfig::default().validate().is_ok());
        assert!(matches!(quick(0, 1).validate(), Err(Error::InvalidConfig(_))));
        assert!(matches!(quick(1, 0).validate(), Err(Error::InvalidConfig(_))));
        let err = text("true", &[], None, &quick(0, 1)).unwrap_err();
        assert!(matches!(err, Error::InvalidConfig(_)), "{err}");
    }

    #[test]
    fn test_run_process_delivers_stdin() {
        let got = text("cat", &[], Some(b"hello"), &quick(10_000, 1024)).unwrap();
        assert_eq!(got, ProcessOutput { code: Some(0), stdout: b"hello".to_vec(), stderr: Vec::new() });
    }

    #[test]
    fn test_run_process_large_stdin_echo_does_not_deadlock() {
        let input = vec![b'x'; 8 * 1024 * 1024];
        let got = text("cat", &[], Some(&input), &quick(20_000, 16 * 1024 * 1024)).unwrap();
        assert_eq!(got.stdout.len(), input.len());
    }

    #[test]
    fn test_run_process_large_stdin_respects_a_lower_cap() {
        let input = vec![b'x'; 8 * 1024 * 1024];
        let err = text("cat", &[], Some(&input), &quick(20_000, 1024 * 1024)).unwrap_err();
        assert!(matches!(err, Error::ProcessOutputTooLarge { limit: 1_048_576, .. }), "{err}");
    }

    #[test]
    fn test_run_process_child_exiting_without_reading_stdin_is_ok() {
        let input = vec![b'x'; 1024 * 1024];
        let got = text("true", &[], Some(&input), &quick(10_000, 1024)).unwrap();
        assert_eq!(got.code, Some(0));
    }

    #[test]
    fn test_run_process_returns_nonzero_status_with_output() {
        let got = text("sh", &["-c", "echo out; echo err >&2; exit 3"], None, &quick(10_000, 1024)).unwrap();
        assert_eq!(got, ProcessOutput { code: Some(3), stdout: b"out\n".to_vec(), stderr: b"err\n".to_vec() });
    }

    #[test]
    fn test_run_process_times_out_and_kills() {
        let started = Instant::now();
        let err = text("sleep", &["30"], None, &quick(100, 1024)).unwrap_err();
        assert!(matches!(&err, Error::ProcessTimeout { program, .. } if program == "sleep"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn test_run_process_missing_program_is_a_spawn_error() {
        let err = text("/definitely/not/a/program", &[], None, &quick(1000, 10)).unwrap_err();
        assert!(matches!(err, Error::ProcessSpawn { .. }), "{err}");
    }

    #[test]
    fn test_run_process_passes_the_parent_environment_through() {
        let got = text("env", &[], None, &quick(10_000, 1 << 20)).unwrap();
        let seen: Vec<String> = String::from_utf8(got.stdout).unwrap().lines().map(str::to_owned).collect();
        let git_lines = |lines: &[String]| {
            let mut git: Vec<String> = lines.iter().filter(|l| l.starts_with("GIT_")).cloned().collect();
            git.sort();
            git
        };
        let mut parent: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        parent.sort();
        assert_eq!(git_lines(&seen), git_lines(&parent));
        let path = format!("PATH={}", std::env::var("PATH").unwrap());
        assert!(seen.contains(&path), "environment was not inherited");
    }

    #[test]
    fn test_run_process_honours_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let got = run_process(OsStr::new("pwd"), &[] as &[&str], Some(dir.path()), None, &quick(10_000, 4096)).unwrap();
        let printed = String::from_utf8(got.stdout).unwrap();
        assert_eq!(Path::new(printed.trim()).canonicalize().unwrap(), dir.path().canonicalize().unwrap());
    }

    #[test]
    fn test_run_git_with_input_batch_check_returns_the_object_line() {
        let dir = tempfile::tempdir().unwrap();
        let config = GitConfig::default();
        run_git(dir.path(), &["init", "-q"], &config).unwrap();
        std::fs::write(dir.path().join("a.txt"), "hi\n").unwrap();
        run_git(dir.path(), &["add", "a.txt"], &config).unwrap();
        run_git(dir.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "one"], &config)
            .unwrap();
        let got = run_git_with_input(dir.path(), &["cat-file", "--batch-check"], b"HEAD:a.txt\n", &config).unwrap();
        let line = String::from_utf8(got).unwrap();
        assert!(line.trim_end().ends_with(" blob 3"), "{line}");
    }

    #[test]
    fn test_run_process_blocked_stdin_child_times_out_quickly() {
        let input = vec![b'x'; 8 * 1024 * 1024];
        let started = Instant::now();
        let err = text("sleep", &["30"], Some(&input), &quick(200, 1024)).unwrap_err();
        assert!(matches!(err, Error::ProcessTimeout { .. }), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn test_run_process_plain_output_over_the_cap_is_an_error() {
        let err = text("sh", &["-c", "head -c 100000 /dev/zero"], None, &quick(10_000, 1000)).unwrap_err();
        assert!(matches!(&err, Error::ProcessOutputTooLarge { program, limit: 1000, .. } if program == "sh"), "{err}");
    }

    #[test]
    fn test_run_process_timeout_error_carries_stderr_tail_and_readable_duration() {
        let err = text("sh", &["-c", "echo warming up >&2; sleep 30"], None, &quick(300, 1024)).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("300ms"), "{message}");
        assert!(message.contains("warming up"), "{message}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_run_process_timeout_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {}; sleep 30", pid_file.display());
        let started = Instant::now();
        let err = text("sh", &["-c", &script], None, &quick(500, 1024)).unwrap_err();
        assert!(matches!(err, Error::ProcessTimeout { .. }), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        let gone = |pid: &str| match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
            Err(_) => true,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(&pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(gone(&pid), "grandchild {pid} survived");
    }

    #[test]
    fn test_run_git_with_input_failing_command_is_git_failed_with_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_git_with_input(dir.path(), &["cat-file", "--batch-check"], b"HEAD\n", &GitConfig::default())
            .unwrap_err();
        assert!(matches!(&err, Error::GitFailed { code: Some(128), stderr } if !stderr.is_empty()), "{err}");
    }

    #[test]
    fn test_run_git_with_input_timeout_maps_to_git_timeout() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"], &GitConfig::default()).unwrap();
        let args = ["-c", "alias.hang=!sleep 30", "hang"];
        let err = run_git_with_input(dir.path(), &args, b"x", &quick_git(300, 1024)).unwrap_err();
        assert!(matches!(err, Error::GitTimeout { .. }), "{err}");
    }

    #[test]
    fn test_run_git_with_input_cap_maps_to_git_output_too_large() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"], &GitConfig::default()).unwrap();
        let args = ["-c", "alias.echo=!cat", "echo"];
        let err = run_git_with_input(dir.path(), &args, &vec![b'x'; 100_000], &quick_git(10_000, 1000)).unwrap_err();
        assert!(matches!(err, Error::GitOutputTooLarge { limit: 1000, .. }), "{err}");
    }

    #[test]
    fn test_run_git_rejects_an_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_git(dir.path(), &["--version"], &quick_git(0, 10)).unwrap_err();
        assert!(matches!(err, Error::InvalidConfig(_)), "{err}");
    }

    #[test]
    fn test_run_command_cancelled_run_returns_promptly_and_kills_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let cancel = CancelFlag::new();
        let tripper = {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                cancel.cancel();
            })
        };
        let started = Instant::now();
        let script = format!("echo $$ > {}; sleep 30", pid_file.display());
        let err = run_command(sh(&script), None, &quick(60_000, 1024), Some(&cancel)).unwrap_err();
        tripper.join().unwrap();
        assert!(matches!(err, RunError::Cancelled), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists()
                || std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z")),
            "child {pid} survived"
        );
    }

    #[test]
    fn test_run_git_a_tripped_flag_is_a_typed_cancelled_error() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"], &GitConfig::default()).unwrap();
        let cancel = CancelFlag::new();
        cancel.cancel();
        let config = GitConfig { cancel: Some(cancel), ..GitConfig::default() };
        let err = run_git(dir.path(), &["status"], &config).unwrap_err();
        assert!(matches!(&err, Error::Cancelled { program } if program == "git"), "{err}");
    }

    #[test]
    fn test_batch_ssh_command_cases() {
        let cases = [
            ("nothing configured", None, None, "ssh -o BatchMode=yes"),
            ("config only", None, Some("ssh -i key"), "ssh -i key -o BatchMode=yes"),
            ("env beats config", Some("env-ssh"), Some("cfg-ssh"), "env-ssh -o BatchMode=yes"),
            ("blank env falls through", Some(" "), Some("cfg-ssh"), "cfg-ssh -o BatchMode=yes"),
        ];
        for (name, env, config, expected) in cases {
            assert_eq!(batch_ssh_command(env, config), expected, "{name}");
        }
    }

    #[test]
    fn test_ssh_identity_options_survive_the_shell_and_ssh() {
        let identity = SshIdentity { private_key: "/d/it's 5%/key".into(), known_hosts: "/d/it's 5%/hosts".into() };
        let script = format!("printf '%s\\n' {}", identity.options());
        let got = run_process(OsStr::new("sh"), &["-c", &script], None, None, &ProcessConfig::default()).unwrap();
        let words = String::from_utf8(got.stdout).unwrap();
        let words: Vec<&str> = words.lines().collect();
        assert_eq!(words[..2], ["-o", "IdentityFile=\"/d/it's 5%%/key\""]);
        assert_eq!(words[2..4], ["-o", "UserKnownHostsFile=\"/d/it's 5%%/hosts\""]);
        assert!(words.contains(&"IdentitiesOnly=yes") && words.contains(&"IdentityAgent=none"), "{words:?}");
    }

    #[test]
    fn test_isolate_user_config_keeps_the_config_files_but_still_never_prompts() {
        let mut command = Command::new("env");
        isolate(&mut command, ["GIT_DIR", "PATH"].iter().map(OsString::from), true);
        let got = run(command, None, &quick(10_000, 1 << 20)).unwrap();
        let text = String::from_utf8(got.stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"GIT_TERMINAL_PROMPT=0"), "{text}");
        assert!(!lines.iter().any(|l| l.starts_with("GIT_CONFIG_GLOBAL=") || l.starts_with("GIT_CONFIG_NOSYSTEM=")));
    }

    #[test]
    fn test_git_command_user_config_run_refuses_every_askpass_prompt() {
        let args = ["fetch", "origin"];
        let plain = git_command(Path::new("/r"), &args, None);
        assert!(!plain.get_args().any(|a| a == NO_CREDENTIAL_PROMPT), "no extra flags without the user's config");
        assert!(plain.get_envs().all(|(name, value)| name != "GIT_ASKPASS" || value.is_none()));

        let askpass = Path::new("/usr/bin/false");
        let command = git_command(Path::new("/r"), &args, Some(askpass));
        let got: Vec<&OsStr> = command.get_args().collect();
        let flag = got.iter().position(|a| *a == NO_CREDENTIAL_PROMPT).expect("credential.interactive=never");
        assert_eq!(got[flag - 1], "-c");
        assert!(flag < got.iter().position(|a| *a == "fetch").expect("subcommand"), "a global option, before fetch");
        let env = |key: &str| command.get_envs().find(|(name, _)| *name == key).and_then(|(_, value)| value);
        for key in ["GIT_ASKPASS", "SSH_ASKPASS"] {
            assert_eq!(env(key), Some(askpass.as_os_str()), "{key}");
        }
        assert_eq!(env("SSH_ASKPASS_REQUIRE"), Some(OsStr::new("never")));
        assert_eq!(env("GIT_TERMINAL_PROMPT"), Some(OsStr::new("0")));
    }

    #[test]
    fn test_failing_program_is_an_executable_that_fails() {
        let program = failing_program().unwrap();
        assert!(!Command::new(program).status().unwrap().success());
    }

    #[test]
    fn test_ssh_command_reads_the_configured_command_and_appends_batch_mode() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"], &GitConfig::default()).unwrap();
        if std::env::var(SSH_COMMAND_ENV).is_err() {
            let plain = ssh_command(dir.path(), &quick(10_000, 1024), None).unwrap();
            assert!(plain.ends_with(SSH_BATCH_MODE), "{plain}");
            run_git(dir.path(), &["config", SSH_COMMAND_CONFIG, "myssh -v"], &GitConfig::default()).unwrap();
            assert_eq!(ssh_command(dir.path(), &quick(10_000, 1024), None).unwrap(), "myssh -v -o BatchMode=yes");
        }
    }

    #[test]
    fn test_run_git_ignores_the_hooks_of_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = GitConfig::default();
        run_git(dir.path(), &["init", "-q"], &config).unwrap();
        let marker = dir.path().join("hook-ran");
        let hook = dir.path().join(".git/hooks/reference-transaction");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&hook, perms).unwrap();
        let blob = run_git_with_input(dir.path(), &["hash-object", "-w", "--stdin"], b"x", &config).unwrap();
        let blob = String::from_utf8(blob).unwrap();
        run_git(dir.path(), &["update-ref", "refs/cel/probe", blob.trim()], &config).unwrap();
        assert!(!marker.exists(), "the hook ran");
    }
}
