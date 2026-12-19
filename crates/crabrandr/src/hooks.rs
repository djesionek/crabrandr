//! Hooks: user commands run before and after an apply (R-DMN-4).
//!
//! The rule implemented here is SPEC R-DMN-4: "A failing or hanging hook (timeout default
//! 10 s) is logged and does not block the apply." A hook never fails or reverts an apply;
//! every problem ends as a log line and a [`HookOutcome`].
//!
//! # What runs
//!
//! `pre_apply` hooks run before the layout is applied, `post_apply` hooks after it was
//! applied (and saved, or the save failed). Within an event the global hooks (`[hooks]` in
//! the configuration) run first, then those of the profile applied, each list in order,
//! one at a time. If the apply fails, no `post_apply` hook runs. Trial applies run the
//! hooks too: `pre_apply` before the trial starts, `post_apply` once its layout is on
//! screen; confirming or reverting a trial runs none.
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
//! - stdout and stderr captured, at most [`OUTPUT_CAP`] bytes each, and logged;
//! - a cleaned environment: nothing is inherited except the variables of [`INHERITED_ENV`]
//!   and every `LC_*` variable, plus the `CRABRANDR_*` variables below;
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
//! A hook that detaches a child of its own (`setsid`, a daemon) escapes the kill; one that
//! merely backgrounds a job stays in the group and is killed only if the hook itself times
//! out.

use std::{
    collections::BTreeMap,
    io::{self, Read},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use crabrandr_core::{
    config::Config,
    model::{Fingerprint, Hooks},
};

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
const OUTPUT_GRACE: Duration = Duration::from_millis(500);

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

    /// The global hooks and the timeout from the configuration, run as real processes.
    pub fn from_config(config: &Config) -> Self {
        Self::new(
            Hooks {
                pre_apply: config.hooks.pre_apply.clone(),
                post_apply: config.hooks.post_apply.clone(),
            },
            Duration::from_secs(config.hooks.hook_timeout_s),
            Box::new(SystemRunner),
        )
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
        let env = hook_env(std::env::vars(), event, context);
        let commands = list(&self.global, event)
            .iter()
            .chain(profile.map(|hooks| list(hooks, event)).unwrap_or_default());
        commands
            .map(|command| self.run_one(event, command, &env))
            .collect()
    }

    fn run_one(
        &self,
        event: HookEvent,
        command: &str,
        env: &BTreeMap<String, String>,
    ) -> HookOutcome {
        let status = match split_command(command) {
            Err(why) => HookStatus::Invalid(why),
            Ok(mut words) => {
                let program = words.remove(0);
                let spec = CommandSpec {
                    program,
                    args: words,
                    env: env.clone(),
                };
                match self.runner.run(&spec, self.timeout) {
                    Err(error) => HookStatus::SpawnFailed(error.to_string()),
                    Ok(result) => {
                        log_output(event, command, &result);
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
        match &status {
            HookStatus::Succeeded => tracing::info!(event, command, "hook finished"),
            HookStatus::Failed(Some(code)) => {
                tracing::warn!(event, command, code, "hook failed; the apply goes on");
            }
            HookStatus::Failed(None) => {
                tracing::warn!(
                    event,
                    command,
                    "hook was ended by a signal; the apply goes on"
                );
            }
            HookStatus::TimedOut => tracing::warn!(
                event,
                command,
                timeout_s = self.timeout.as_secs(),
                "hook timed out and was killed; the apply goes on"
            ),
            HookStatus::SpawnFailed(why) => {
                tracing::warn!(event, command, %why, "hook could not be started; the apply goes on");
            }
            HookStatus::Invalid(why) => {
                tracing::warn!(event, command, %why, "hook is not a valid command; skipped");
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

fn log_output(event: HookEvent, command: &str, result: &ProcessResult) {
    for (stream, bytes) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
        if !bytes.is_empty() {
            tracing::info!(
                event = event.as_str(),
                command,
                stream,
                truncated = result.truncated,
                output = %String::from_utf8_lossy(bytes),
                "hook output"
            );
        }
    }
}

/// The environment of a hook: the allowed part of `parent`, then the `CRABRANDR_*`
/// variables.
pub fn hook_env(
    parent: impl IntoIterator<Item = (String, String)>,
    event: HookEvent,
    context: HookContext<'_>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = parent
        .into_iter()
        .filter(|(name, _)| INHERITED_ENV.contains(&name.as_str()) || name.starts_with("LC_"))
        .collect();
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

/// Runs processes for real: see the [module docs](self) for what each one gets.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl ProcessRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult> {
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
        let stdout = child.stdout.take().map(read_capped_in_thread);
        let stderr = child.stderr.take().map(read_capped_in_thread);

        // A thread owns the child and reaps it, so this one can wait with a timeout.
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = done_tx.send(child.wait());
        });

        let finish = match done_rx.recv_timeout(timeout) {
            Ok(status) => Finish::Exited(status?.code()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(group) = group {
                    // The group may be gone already (it ended just now): nothing to kill.
                    let _ =
                        rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                }
                // Reaped once killed; bounded in case something unkillable holds it.
                let _ = done_rx.recv_timeout(REAP_GRACE);
                Finish::TimedOut
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(
                    "the process waiter ended without a status",
                ));
            }
        };
        // A process left running in the background may keep the pipes open: do not wait
        // for them beyond a grace period.
        let (stdout, cut_out) = collect(stdout);
        let (stderr, cut_err) = collect(stderr);
        Ok(ProcessResult {
            finish,
            stdout,
            stderr,
            truncated: cut_out || cut_err,
        })
    }
}

type Captured = (Vec<u8>, bool);

fn read_capped_in_thread(pipe: impl Read + Send + 'static) -> mpsc::Receiver<Captured> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(read_capped(pipe, OUTPUT_CAP));
    });
    rx
}

/// Reads to the end, keeping the first `cap` bytes; the rest is read and dropped so the
/// writer never blocks on a full pipe.
fn read_capped(mut pipe: impl Read, cap: usize) -> Captured {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap - kept.len();
                kept.extend_from_slice(&chunk[..n.min(room)]);
                truncated |= n > room;
            }
        }
    }
    (kept, truncated)
}

fn collect(rx: Option<mpsc::Receiver<Captured>>) -> Captured {
    rx.and_then(|rx| rx.recv_timeout(OUTPUT_GRACE).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
