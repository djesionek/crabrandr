//! Hooks: user commands run before and after an apply (R-DMN-4).
//!
//! The rule implemented here is SPEC R-DMN-4: "A failing or hanging hook (timeout default
//! 10 s) is logged and does not block the apply." A hook never fails or reverts an apply;
//! every problem ends as a log line and a [`HookOutcome`].
//!
//! # What runs
//!
//! `pre_apply` hooks run before the layout is applied, `post_apply` hooks once the layout
//! is on screen, also when only saving the profile failed. Within an event the global hooks
//! (`[hooks]` in the configuration) run first, then those of the profile applied, each list
//! in order, one at a time. If the apply itself fails, no `post_apply` hook runs. A trial
//! apply runs both: `pre_apply` before the trial starts, `post_apply` once its layout is on
//! screen. Confirming or reverting a trial, and crash recovery, run none. `pre_apply` can
//! have run without an apply following: the apply may be refused after the hooks (the
//! pause gate says no, or a check fails once the hooks have run).
//!
//! A hook may change the layout (`xrandr` in a `pre_apply` hook). The daemon reads the
//! screen again once the hook returned, so such a change is its own; a hook must finish
//! its layout changes before it returns, as a change a background child makes later counts
//! as made outside the daemon and may be saved (SPEC §7 case 10).
//!
//! # How a hook runs
//!
//! SPEC gives the hooks as commands, not shell lines, so no shell is involved: the string is
//! split into words ([`split_command`]) and the first word is executed directly with the
//! others as its arguments. The split understands whitespace, `'single'` and `"double"`
//! quotes (inside double quotes `\"` and `\\` are escapes) and a backslash outside quotes.
//! It does no expansion at all: no `$VAR`, `~`, globbing, pipes or redirections. For those,
//! write the shell out: `sh -c 'notify-send "docked" && xset r rate 200 30'`.
//!
//! Each hook gets:
//!
//! - its own process group, so a timeout kills the whole tree (SIGKILL to the group);
//! - stdin closed (`/dev/null`);
//! - stdout and stderr captured, at most [`OUTPUT_CAP`] bytes each, and logged at debug
//!   level only (it may hold secrets); the info line carries the hook kind, the program
//!   name, the exit status and the duration, never the arguments;
//! - a cleaned environment: nothing is inherited except the variables of [`INHERITED_ENV`]
//!   and every `LC_*` variable, plus the `CRABRANDR_*` variables below. The environment is
//!   read as raw bytes: a variable that is not valid UTF-8 is never an error; if its name
//!   is not allowed it is ignored, and if an allowed one has a value that is not UTF-8 that
//!   variable is left out (and noted in the debug log);
//! - the timeout of `hooks.hook_timeout_s` (at least [`MIN_HOOK_TIMEOUT`]), for each hook
//!   separately.
//!
//! | Variable | Value |
//! |---|---|
//! | `CRABRANDR_HOOK` | `pre_apply` or `post_apply` |
//! | `CRABRANDR_FINGERPRINT` | the fingerprint of the setup the layout is applied to |
//! | `CRABRANDR_PROFILE` | the name of the profile applied; empty when the layout is not a saved profile |
//!
//! The working directory is the one the process was started in.
//!
//! A program name without a slash is looked up in the `PATH` passed to the hook: the `PATH`
//! of the process that applies (the daemon, the CLI or the GUI), not a login shell's. A hook
//! that needs more says so with an absolute path.
//!
//! A hook that detaches a child of its own (`setsid`, a daemon) escapes the kill; one that
//! merely backgrounds a job stays in the group and is killed only if the hook itself times
//! out.
//!
//! # Time bounds
//!
//! A hook takes at most its timeout plus [`OUTPUT_GRACE`] (0.5 s). The calling thread
//! sleeps in `poll(2)` on the output pipes and on the process itself and wakes when there is
//! output to read, a pipe is closed, the process ended, or the deadline is reached. After
//! the hook process ended, or was killed on the timeout, its output pipes are read for at
//! most [`OUTPUT_GRACE`] more: a background child that keeps them open (`sh -c 'x &'`) does
//! not hold the apply up beyond that. Then our ends are closed, no thread or file
//! descriptor is left behind, and whatever was read so far is kept and logged. (Only if the
//! kernel does not reap a killed process does the wait extend, by at most [`REAP_GRACE`] of
//! 5 s.)
//!
//! Because our ends of the pipes are closed after the grace period, a background child that
//! writes to its stdout or stderr after that gets `SIGPIPE` (and, by default, dies) or
//! `EPIPE`; its later output is lost, never logged.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{self, Read},
    os::{
        fd::{AsFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crabrandr_core::model::{Fingerprint, Hooks};

/// The most of a hook's stdout and of its stderr that is kept (and logged).
pub const OUTPUT_CAP: usize = 16 * 1024;

/// The shortest timeout a hook gets (SPEC §5: `hook_timeout_s` is at least 1).
pub const MIN_HOOK_TIMEOUT: Duration = Duration::from_secs(1);

/// The variables a hook inherits from the process that runs it, besides `LC_*`. Everything
/// else is dropped.
pub const INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TMPDIR",
    "DISPLAY",
    "XAUTHORITY",
    "I3SOCK",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_SESSION_TYPE",
];

/// How long the real runner waits for a killed process group to be reaped, and for the
/// output pipes to close after the process ended. Hang guards, not tuning.
const REAP_GRACE: Duration = Duration::from_secs(5);
/// See the module docs, "Time bounds".
pub const OUTPUT_GRACE: Duration = Duration::from_millis(500);
/// The longest the real runner sleeps in one `poll` when it has no way to be woken by the
/// process ending (no pidfd), so that an exit is noticed within this long.
const POLL_FALLBACK: Duration = Duration::from_millis(5);

/// Which hook list runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    PreApply,
    PostApply,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreApply => "pre_apply",
            Self::PostApply => "post_apply",
        }
    }
}

/// What a hook is told about the apply.
#[derive(Debug, Clone, Copy)]
pub struct HookContext<'a> {
    /// The profile applied, if the layout came from a saved profile.
    pub profile: Option<&'a str>,
    pub fingerprint: &'a Fingerprint,
}

/// A process to run: the program, its arguments and its whole environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// It exited with this code, or was ended by a signal (`None`).
    Exited(Option<i32>),
    /// It did not end within the timeout; the process group was killed.
    TimedOut,
}

/// What running a process gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessResult {
    pub finish: Finish,
    /// At most [`OUTPUT_CAP`] bytes.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// More output was written than kept.
    pub truncated: bool,
}

/// Runs a process to its end or to the timeout. Behind a trait so the hook logic and the
/// engine are tested with a fake that takes no time; time reaches it as the `timeout`
/// argument.
pub trait ProcessRunner: Send {
    /// Runs `spec` for at most `timeout`, killing the whole process tree when it passes.
    /// `Err` means the process could not be started.
    fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult>;
}

/// How one hook ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookStatus {
    Succeeded,
    /// Exited with a non-zero code, or was ended by a signal (`None`).
    Failed(Option<i32>),
    TimedOut,
    /// The program could not be started.
    SpawnFailed(String),
    /// The configured string is not a command (empty, or a quote left open).
    Invalid(String),
}

/// The result of one hook, for the log and for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutcome {
    /// The command as configured.
    pub command: String,
    pub status: HookStatus,
}

/// The hooks of one process: the global lists, the timeout and what runs a command.
pub struct HookExec {
    global: Hooks,
    timeout: Duration,
    runner: Box<dyn ProcessRunner>,
}

impl HookExec {
    /// No global hooks and the real runner: what an engine has until told otherwise.
    pub fn none() -> Self {
        Self::new(Hooks::default(), MIN_HOOK_TIMEOUT, Box::new(SystemRunner))
    }

    /// Global hooks and a timeout (raised to [`MIN_HOOK_TIMEOUT`] if shorter) run by
    /// `runner`.
    pub fn new(global: Hooks, timeout: Duration, runner: Box<dyn ProcessRunner>) -> Self {
        Self {
            global,
            timeout: timeout.max(MIN_HOOK_TIMEOUT),
            runner,
        }
    }

    /// Whether `event` has anything to run for a profile with these hooks.
    pub fn has_any(&self, event: HookEvent, profile: Option<&Hooks>) -> bool {
        !list(&self.global, event).is_empty()
            || profile.is_some_and(|hooks| !list(hooks, event).is_empty())
    }

    /// Runs the global hooks of `event`, then those of the profile, each one to its end or
    /// the timeout. Never fails: every problem is logged and returned.
    ///
    /// Blocks for as long as the hooks run: up to the timeout for each. Callers must not
    /// hold anything the daemon needs to stay responsive.
    pub fn run(
        &self,
        event: HookEvent,
        profile: Option<&Hooks>,
        context: HookContext<'_>,
    ) -> Vec<HookOutcome> {
        self.run_with_env(std::env::vars_os(), event, profile, context)
    }

    /// [`run`](Self::run) with the parent environment given, for tests. Returns at once,
    /// without looking at the environment, when there is nothing to run.
    pub(crate) fn run_with_env(
        &self,
        parent_env: impl IntoIterator<Item = (OsString, OsString)>,
        event: HookEvent,
        profile: Option<&Hooks>,
        context: HookContext<'_>,
    ) -> Vec<HookOutcome> {
        let commands: Vec<&String> = list(&self.global, event)
            .iter()
            .chain(profile.map(|hooks| list(hooks, event)).unwrap_or_default())
            .collect();
        if commands.is_empty() {
            return Vec::new();
        }
        let env = hook_env(parent_env, event, context);
        commands
            .into_iter()
            .map(|command| self.run_one(event, command, &env))
            .collect()
    }

    fn run_one(
        &self,
        event: HookEvent,
        command: &str,
        env: &BTreeMap<String, String>,
    ) -> HookOutcome {
        let started = Instant::now();
        let mut program_name = String::new();
        let status = match split_command(command) {
            Err(why) => HookStatus::Invalid(why),
            Ok(mut words) => {
                let program = words.remove(0);
                program_name.clone_from(&program);
                let spec = CommandSpec {
                    program,
                    args: words,
                    env: env.clone(),
                };
                match self.runner.run(&spec, self.timeout) {
                    Err(error) => HookStatus::SpawnFailed(error.to_string()),
                    Ok(result) => {
                        log_output(event, &program_name, &result);
                        match result.finish {
                            Finish::Exited(Some(0)) => HookStatus::Succeeded,
                            Finish::Exited(code) => HookStatus::Failed(code),
                            Finish::TimedOut => HookStatus::TimedOut,
                        }
                    }
                }
            }
        };
        let event = event.as_str();
        let program = program_name.as_str();
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &status {
            HookStatus::Succeeded => {
                tracing::info!(
                    event,
                    program,
                    status = "exit 0",
                    duration_ms,
                    "hook finished"
                );
            }
            HookStatus::Failed(Some(code)) => {
                tracing::warn!(
                    event,
                    program,
                    status = %format!("exit {code}"),
                    duration_ms,
                    "hook failed; the apply goes on"
                );
            }
            HookStatus::Failed(None) => {
                tracing::warn!(
                    event,
                    program,
                    status = "ended by a signal",
                    duration_ms,
                    "hook was ended by a signal; the apply goes on"
                );
            }
            HookStatus::TimedOut => tracing::warn!(
                event,
                program,
                status = "timed out",
                timeout_s = self.timeout.as_secs(),
                duration_ms,
                "hook timed out and was killed; the apply goes on"
            ),
            HookStatus::SpawnFailed(why) => {
                tracing::warn!(event, program, %why, "hook could not be started; the apply goes on");
            }
            HookStatus::Invalid(why) => {
                tracing::warn!(event, %why, "hook is not a valid command; skipped");
            }
        }
        HookOutcome {
            command: command.to_owned(),
            status,
        }
    }
}

fn list(hooks: &Hooks, event: HookEvent) -> &[String] {
    match event {
        HookEvent::PreApply => &hooks.pre_apply,
        HookEvent::PostApply => &hooks.post_apply,
    }
}

/// Hook output may contain secrets: debug level only.
fn log_output(event: HookEvent, program: &str, result: &ProcessResult) {
    for (stream, bytes) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
        if !bytes.is_empty() {
            tracing::debug!(
                event = event.as_str(),
                program,
                stream,
                truncated = result.truncated,
                output = %String::from_utf8_lossy(bytes),
                "hook output"
            );
        }
    }
}

/// The environment of a hook: the allowed part of `parent`, then the `CRABRANDR_*`
/// variables. Entries that are not valid UTF-8 are dropped (see the module docs).
pub fn hook_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    event: HookEvent,
    context: HookContext<'_>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (name, value) in parent {
        let Some(name) = name.to_str() else { continue };
        if !(INHERITED_ENV.contains(&name) || name.starts_with("LC_")) {
            continue;
        }
        match value.into_string() {
            Ok(value) => {
                env.insert(name.to_owned(), value);
            }
            Err(_) => tracing::debug!(
                name,
                "environment variable is not UTF-8; not passed to hooks"
            ),
        }
    }
    env.insert("CRABRANDR_HOOK".into(), event.as_str().into());
    env.insert(
        "CRABRANDR_FINGERPRINT".into(),
        context.fingerprint.to_string(),
    );
    env.insert(
        "CRABRANDR_PROFILE".into(),
        context.profile.unwrap_or_default().into(),
    );
    env
}

/// Splits a configured hook into program and arguments, without a shell. See the
/// [module docs](self) for the quoting rules. The result has at least one word.
pub fn split_command(command: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    // Whether a word has started, so that `''` is an empty argument.
    let mut started = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("a single quote is not closed".into()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err("a double quote is not closed".into()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("a double quote is not closed".into()),
                    }
                }
            }
            '\\' => {
                started = true;
                match chars.next() {
                    Some(c) => word.push(c),
                    None => return Err("the command ends with a backslash".into()),
                }
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        words.push(word);
    }
    if words.first().is_none_or(String::is_empty) {
        return Err("the command is empty".into());
    }
    Ok(words)
}

/// Makes sure SIGCHLD is not ignored, before any hook is started.
///
/// A process started with SIGCHLD ignored (some supervisors and shells do that) passes it on
/// across `exec`; the kernel then reaps every child at once, so waiting for a hook fails
/// with ECHILD, its exit code and output are lost and the group kill can hit a reused id.
/// Registering a tokio listener for SIGCHLD replaces the inherited `SIG_IGN` with a handler
/// (no `unsafe` here); the handler stays installed after the listener and the throwaway
/// runtime are dropped, and hooks start with the default disposition again.
///
/// [`SystemRunner::run`] calls it through [`ensure_sigchld_reset`], so no entry point has to
/// remember it. It only enters the throwaway runtime (it does not block on it), so
/// it is fine to call from inside another tokio runtime, as the daemon does.
fn reset_sigchld() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let guard = runtime.enter();
    let listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child());
    drop(guard);
    // Plain `drop` of a runtime panics inside another runtime's context (the daemon's);
    // this one never blocks.
    runtime.shutdown_background();
    drop(listener?);
    Ok(())
}

/// Runs [`reset_sigchld`] until it has succeeded once in this process. A failure is not
/// remembered here: the usual cause, too many open files, passes, and the next hook tries
/// again. The signal driver itself does remember a failed registration of the handler, though
/// (tokio registers once per signal and keeps the result): after that one, every later call
/// fails too, and no hook is started by this process.
///
/// A panic is turned into an error too: tokio panics if it cannot create the socket pair of
/// its signal driver, and that must not unwind into the apply. The panic hook still reports
/// it, and the pair stays uncreated, so a later call can succeed.
fn ensure_sigchld_reset() -> io::Result<()> {
    // Two threads may both find it unset and reset; doing it twice is harmless.
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Acquire) {
        return Ok(());
    }
    std::panic::catch_unwind(reset_sigchld)
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("no message");
            Err(io::Error::other(format!("it panicked: {message}")))
        })
        .map_err(|error| {
            io::Error::new(error.kind(), format!("could not reset SIGCHLD: {error}"))
        })?;
    DONE.store(true, Ordering::Release);
    Ok(())
}

/// Runs processes for real: see the [module docs](self) for what each one gets.
///
/// One thread does everything: the pipes are non-blocking and are read when `poll` says
/// there is something, while the process is waited for, so nothing outlives the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

/// What the runner needs from the process it waits for; [`Child`] in production.
trait TryWait {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
}

impl TryWait for Child {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }
}

fn kill_group(group: Option<rustix::process::Pid>) {
    if let Some(group) = group {
        // The group may be gone already (it ended just now): nothing to kill.
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
}

impl ProcessRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult> {
        // Before any hook starts; while it fails no hook is started.
        ensure_sigchld_reset()?;
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, with the child as leader: the group id is the child's pid.
            .process_group(0)
            .spawn()?;
        let group = rustix::process::Pid::from_raw(
            i32::try_from(child.id()).expect("a process id fits an i32"),
        );
        // Wakes the poll when the process ends even though a background child keeps the
        // pipes open. Without it (an old kernel, a sandbox) the poll is cut short instead.
        let pidfd = group.and_then(|pid| {
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
        });
        let mut stdout = Capture::new(child.stdout.take());
        let mut stderr = Capture::new(child.stderr.take());

        let deadline = Instant::now() + timeout;
        let finish = await_finish(
            &mut child,
            group,
            pidfd.as_ref(),
            (&mut stdout, &mut stderr),
            deadline,
        )?;
        // A process left running in the background may keep the pipes open: read what
        // comes for a grace period, then close our ends.
        let grace_end = Instant::now() + OUTPUT_GRACE;
        loop {
            stdout.drain();
            stderr.drain();
            let now = Instant::now();
            if (stdout.is_closed() && stderr.is_closed()) || now >= grace_end {
                break;
            }
            wait_ready(&stdout, &stderr, Wake::Pipes, grace_end - now);
        }
        Ok(ProcessResult {
            finish,
            truncated: stdout.truncated || stderr.truncated,
            stdout: stdout.kept,
            stderr: stderr.kept,
        })
    }
}

/// Reads the pipes and waits for `child` to end, or kills its process group at `deadline`.
/// If waiting for the process fails, the group is killed before the error is returned:
/// nothing may be left running that nobody watches.
fn await_finish(
    child: &mut impl TryWait,
    group: Option<rustix::process::Pid>,
    pidfd: Option<&OwnedFd>,
    (stdout, stderr): (
        &mut Capture<std::process::ChildStdout>,
        &mut Capture<std::process::ChildStderr>,
    ),
    deadline: Instant,
) -> io::Result<Finish> {
    loop {
        stdout.drain();
        stderr.drain();
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Finish::Exited(status.code())),
            Ok(None) => {}
            Err(error) => {
                // Safe for the reason given at the deadline kill below.
                kill_group(group);
                return Err(error);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            // Killing by group id is safe only because nothing in this crate reaps children
            // elsewhere (no `wait(-1)`, no other `Child` waited for behind our back) and
            // SIGCHLD is not ignored (`SystemRunner::run` starts no hook before it has reset
            // it, even if we were started with it ignored): an unreaped or failed-to-wait
            // child stays a zombie that holds its pid (and so the group id), so the id cannot
            // be reused by an unrelated process before this kill. The same holds for the kill
            // after a failed wait above.
            kill_group(group);
            // Reaped once killed; bounded in case something unkillable holds it.
            let reap_by = Instant::now() + REAP_GRACE;
            while child.try_wait()?.is_none() && Instant::now() < reap_by {
                // Draining closes a hung-up pipe, which `poll` would report again at once.
                stdout.drain();
                stderr.drain();
                wait_ready(stdout, stderr, Wake::Process(pidfd), POLL_FALLBACK);
            }
            return Ok(Finish::TimedOut);
        }
        wait_ready(stdout, stderr, Wake::Process(pidfd), deadline - now);
    }
}

/// What besides the pipes `wait_ready` is to wake for.
#[derive(Clone, Copy)]
enum Wake<'a> {
    /// The process is still being waited for. With a pidfd its end wakes the poll; without
    /// one the poll is cut to [`POLL_FALLBACK`] so that an exit is noticed.
    Process(Option<&'a OwnedFd>),
    /// Only the pipes matter (the process is reaped): no short wake-ups.
    Pipes,
}

/// Sleeps until an open pipe is readable or closed, the process behind the pidfd ended, or
/// `timeout` passed (cut to [`POLL_FALLBACK`] for `Wake::Process(None)`). Does not report
/// which: the caller looks. An interrupted `poll` returns early; any other failure sleeps
/// for [`POLL_FALLBACK`] (at most `timeout`) so the caller's loop does not spin.
fn wait_ready(
    stdout: &Capture<std::process::ChildStdout>,
    stderr: &Capture<std::process::ChildStderr>,
    wake: Wake<'_>,
    timeout: Duration,
) {
    use rustix::event::{PollFd, PollFlags};
    let mut fds = Vec::with_capacity(3);
    // Hangup is always reported, whatever is asked for.
    if let Some(pipe) = &stdout.pipe {
        fds.push(PollFd::new(pipe, PollFlags::IN));
    }
    if let Some(pipe) = &stderr.pipe {
        fds.push(PollFd::new(pipe, PollFlags::IN));
    }
    let timeout = match wake {
        Wake::Process(Some(pidfd)) => {
            fds.push(PollFd::new(pidfd, PollFlags::IN));
            timeout
        }
        Wake::Process(None) => timeout.min(POLL_FALLBACK),
        Wake::Pipes => timeout,
    };
    let sleep_if_poll_fails = timeout;
    let timeout = rustix::event::Timespec {
        tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(timeout.subsec_nanos()),
    };
    match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        // Failing at once, again and again, would make the callers spin until their deadline.
        Err(_) => std::thread::sleep(sleep_if_poll_fails.min(POLL_FALLBACK)),
    }
}

/// One non-blocking output pipe and what was read from it. Dropping it closes the pipe.
struct Capture<R> {
    pipe: Option<R>,
    kept: Vec<u8>,
    truncated: bool,
}

impl<R: Read + AsFd> Capture<R> {
    fn new(pipe: Option<R>) -> Self {
        // If it cannot be made non-blocking it is not read at all: better no output than a
        // hang.
        let pipe =
            pipe.filter(|pipe| rustix::fs::fcntl_setfl(pipe, rustix::fs::OFlags::NONBLOCK).is_ok());
        Self {
            pipe,
            kept: Vec::new(),
            truncated: false,
        }
    }

    fn is_closed(&self) -> bool {
        self.pipe.is_none()
    }

    /// Reads what is there now, keeping the first [`OUTPUT_CAP`] bytes; the rest is read
    /// and dropped so the writer never blocks on a full pipe. The pipe is closed at its
    /// end or on an error.
    fn drain(&mut self) {
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };
        let mut chunk = [0u8; 4096];
        // Bounded, so a writer that never pauses cannot keep us here.
        for _ in 0..64 {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    self.pipe = None;
                    return;
                }
                Ok(n) => {
                    let room = OUTPUT_CAP - self.kept.len();
                    self.kept.extend_from_slice(&chunk[..n.min(room)]);
                    self.truncated |= n > room;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.pipe = None;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
