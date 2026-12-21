use std::{
    ffi::OsString,
    fs,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};

use super::*;
use crate::testutil::{HANG_GUARD, TempDir};

/// A runner that takes no time: it records each call and answers from a script.
#[derive(Clone, Default)]
struct FakeRunner {
    calls: Arc<Mutex<Vec<(CommandSpec, Duration)>>>,
    /// Answers by program name; a program not listed exits 0.
    answers: Arc<Mutex<BTreeMap<String, Answer>>>,
}

#[derive(Clone)]
enum Answer {
    Exit(i32),
    Timeout,
    Signal,
    CannotStart,
}

impl FakeRunner {
    fn answer(self, program: &str, answer: Answer) -> Self {
        self.answers.lock().unwrap().insert(program.into(), answer);
        self
    }

    fn programs(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(spec, _)| spec.program.clone())
            .collect()
    }
}

impl ProcessRunner for FakeRunner {
    fn run(&self, spec: &CommandSpec, timeout: Duration) -> io::Result<ProcessResult> {
        self.calls.lock().unwrap().push((spec.clone(), timeout));
        let answer = self.answers.lock().unwrap().get(&spec.program).cloned();
        let finish = match answer {
            None => Finish::Exited(Some(0)),
            Some(Answer::Exit(code)) => Finish::Exited(Some(code)),
            Some(Answer::Signal) => Finish::Exited(None),
            Some(Answer::Timeout) => Finish::TimedOut,
            Some(Answer::CannotStart) => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such program"));
            }
        };
        Ok(ProcessResult {
            finish,
            stdout: b"out".to_vec(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

fn hooks(pre: &[&str], post: &[&str]) -> Hooks {
    Hooks {
        pre_apply: pre.iter().map(|s| s.to_string()).collect(),
        post_apply: post.iter().map(|s| s.to_string()).collect(),
    }
}

fn exec(global: Hooks, timeout_s: u64, runner: &FakeRunner) -> HookExec {
    HookExec::new(
        global,
        Duration::from_secs(timeout_s),
        Box::new(runner.clone()),
    )
}

fn context(fingerprint: &Fingerprint) -> HookContext<'_> {
    HookContext {
        profile: Some("desk"),
        fingerprint,
    }
}

fn statuses(outcomes: &[HookOutcome]) -> Vec<HookStatus> {
    outcomes.iter().map(|o| o.status.clone()).collect()
}

// --- split_command -----------------------------------------------------------------------

fn split(command: &str) -> Vec<String> {
    split_command(command).unwrap()
}

#[test]
fn a_command_is_split_at_whitespace() {
    assert_eq!(
        split("  notify-send   docked\t now "),
        ["notify-send", "docked", "now"]
    );
}

#[test]
fn quotes_group_words_and_backslashes_escape() {
    assert_eq!(split(r#"a 'b c' "d e" f\ g"#), ["a", "b c", "d e", "f g"]);
    assert_eq!(split(r#"a "x\"y\\z\q""#), ["a", r#"x"y\z\q"#]);
    assert_eq!(split("a '' b"), ["a", "", "b"]);
    assert_eq!(split("a'b'\"c\"d"), ["abcd"]);
}

#[test]
fn nothing_is_expanded() {
    assert_eq!(
        split("a $HOME ~ * | > f"),
        ["a", "$HOME", "~", "*", "|", ">", "f"]
    );
}

#[test]
fn a_string_that_is_not_a_command_is_refused() {
    for bad in ["", "   ", "''", "a 'b", "a \"b", "a\\"] {
        assert!(split_command(bad).is_err(), "{bad:?} should be refused");
    }
}

// --- environment -------------------------------------------------------------------------

#[test]
fn the_environment_is_cleaned_and_carries_the_apply() {
    let parent = [
        ("PATH", "/bin"),
        ("DISPLAY", ":0"),
        ("LC_ALL", "C"),
        ("SECRET_TOKEN", "x"),
        ("LD_PRELOAD", "evil.so"),
        ("CRABRANDR_PROFILE", "forged"),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let fingerprint = Fingerprint::new("fp-1");
    let env = hook_env(parent, HookEvent::PostApply, context(&fingerprint));
    let expected: BTreeMap<String, String> = [
        ("PATH", "/bin"),
        ("DISPLAY", ":0"),
        ("LC_ALL", "C"),
        ("CRABRANDR_HOOK", "post_apply"),
        ("CRABRANDR_FINGERPRINT", "fp-1"),
        ("CRABRANDR_PROFILE", "desk"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    assert_eq!(env, expected);
}

#[test]
fn a_layout_that_is_no_profile_has_an_empty_profile_name() {
    let fingerprint = Fingerprint::new("fp-1");
    let env = hook_env(
        [],
        HookEvent::PreApply,
        HookContext {
            profile: None,
            fingerprint: &fingerprint,
        },
    );
    assert_eq!(env["CRABRANDR_PROFILE"], "");
    assert_eq!(env["CRABRANDR_HOOK"], "pre_apply");
}

// --- running -----------------------------------------------------------------------------

#[test]
fn global_hooks_run_before_those_of_the_profile_in_order() {
    let runner = FakeRunner::default();
    let exec = exec(hooks(&["g1", "g2"], &["gp"]), 10, &runner);
    let profile = hooks(&["p1 --flag 'two words'"], &["pp"]);
    let fingerprint = Fingerprint::new("fp");

    let outcomes = exec.run(HookEvent::PreApply, Some(&profile), context(&fingerprint));
    assert_eq!(statuses(&outcomes), vec![HookStatus::Succeeded; 3]);
    assert_eq!(runner.programs(), ["g1", "g2", "p1"]);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[2].0.args, ["--flag", "two words"]);
    assert_eq!(calls[0].0.env["CRABRANDR_FINGERPRINT"], "fp");
    assert_eq!(calls[0].0.env["CRABRANDR_PROFILE"], "desk");
    assert_eq!(calls[0].0.env["CRABRANDR_HOOK"], "pre_apply");
    drop(calls);

    exec.run(HookEvent::PostApply, Some(&profile), context(&fingerprint));
    assert_eq!(runner.programs(), ["g1", "g2", "p1", "gp", "pp"]);
}

#[test]
fn every_hook_gets_the_configured_timeout_and_at_least_one_second() {
    let runner = FakeRunner::default();
    let fingerprint = Fingerprint::new("fp");
    exec(hooks(&["a", "b"], &[]), 7, &runner).run(HookEvent::PreApply, None, context(&fingerprint));
    exec(hooks(&["c"], &[]), 0, &runner).run(HookEvent::PreApply, None, context(&fingerprint));
    let timeouts: Vec<_> = runner.calls.lock().unwrap().iter().map(|c| c.1).collect();
    assert_eq!(
        timeouts,
        [
            Duration::from_secs(7),
            Duration::from_secs(7),
            MIN_HOOK_TIMEOUT
        ]
    );
}

#[test]
fn a_failing_hook_does_not_stop_the_ones_after_it() {
    let runner = FakeRunner::default()
        .answer("exit3", Answer::Exit(3))
        .answer("hang", Answer::Timeout)
        .answer("killed", Answer::Signal)
        .answer("missing", Answer::CannotStart);
    let exec = exec(
        hooks(&["exit3", "hang", "killed", "missing", "'", "ok"], &[]),
        10,
        &runner,
    );
    let fingerprint = Fingerprint::new("fp");
    let outcomes = exec.run(HookEvent::PreApply, None, context(&fingerprint));

    assert_eq!(
        statuses(&outcomes),
        [
            HookStatus::Failed(Some(3)),
            HookStatus::TimedOut,
            HookStatus::Failed(None),
            HookStatus::SpawnFailed("no such program".into()),
            HookStatus::Invalid("a single quote is not closed".into()),
            HookStatus::Succeeded,
        ]
    );
    assert_eq!(runner.programs().last().unwrap(), "ok");
}

#[test]
fn has_any_looks_at_both_lists_of_the_event() {
    let runner = FakeRunner::default();
    let exec = exec(hooks(&[], &["g"]), 10, &runner);
    assert!(!exec.has_any(HookEvent::PreApply, None));
    assert!(exec.has_any(HookEvent::PostApply, None));
    assert!(exec.has_any(HookEvent::PreApply, Some(&hooks(&["p"], &[]))));
    assert!(!HookExec::none().has_any(HookEvent::PostApply, Some(&Hooks::default())));
}

#[test]
fn a_non_utf8_environment_entry_is_dropped_not_a_panic() {
    use std::os::unix::ffi::OsStringExt;
    let runner = FakeRunner::default();
    let exec = exec(hooks(&["g"], &[]), 10, &runner);
    let fingerprint = Fingerprint::new("fp");
    let parent = vec![
        // Allowed name, value not UTF-8: left out.
        (OsString::from("HOME"), OsString::from_vec(vec![b'/', 0xff])),
        // Name not UTF-8: ignored.
        (OsString::from_vec(vec![0xfe, b'X']), OsString::from("v")),
        (OsString::from("PATH"), OsString::from("/bin")),
    ];
    let outcomes = exec.run_with_env(parent, HookEvent::PreApply, None, context(&fingerprint));
    assert_eq!(statuses(&outcomes), [HookStatus::Succeeded]);
    let calls = runner.calls.lock().unwrap();
    let env = &calls[0].0.env;
    assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    assert!(!env.contains_key("HOME"));
    assert_eq!(env.len(), 4); // PATH and the three CRABRANDR_* variables
}

#[test]
fn nothing_to_run_returns_without_reading_the_environment() {
    let runner = FakeRunner::default();
    let exec = exec(hooks(&[], &["g"]), 10, &runner);
    let fingerprint = Fingerprint::new("fp");
    let parent = std::iter::from_fn(|| panic!("the environment was read"));
    let outcomes = exec.run_with_env(parent, HookEvent::PreApply, None, context(&fingerprint));
    assert!(outcomes.is_empty());
    assert!(runner.programs().is_empty());
}

// --- real processes ----------------------------------------------------------------------

fn sh_available() -> bool {
    std::path::Path::new("/bin/sh").exists()
}

fn real_spec(script: &str, env: &[(&str, &str)]) -> CommandSpec {
    CommandSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

#[test]
fn a_real_process_gets_its_environment_closed_stdin_and_its_output_is_captured() {
    if !sh_available() {
        eprintln!("skipped: no /bin/sh");
        return;
    }
    let spec = real_spec(
        // `read` fails at once on a closed stdin; the exit code proves it did not block.
        "echo \"p=$CRABRANDR_PROFILE s=${CRABRANDR_SECRET-unset}\"; echo err >&2; \
         if read line; then exit 5; else exit 7; fi",
        &[("CRABRANDR_PROFILE", "desk")],
    );
    let result = SystemRunner.run(&spec, HANG_GUARD).unwrap();
    assert_eq!(result.finish, Finish::Exited(Some(7)));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "p=desk s=unset\n");
    assert_eq!(String::from_utf8_lossy(&result.stderr), "err\n");
    assert!(!result.truncated);
}

#[test]
fn real_output_is_capped_and_the_writer_is_not_blocked() {
    if !sh_available() {
        eprintln!("skipped: no /bin/sh");
        return;
    }
    // 200 000 bytes of output, far over the pipe buffer and the cap.
    let spec = real_spec(
        "i=0; while [ $i -lt 2000 ]; do \
         echo 0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789; \
         i=$((i+1)); done",
        &[],
    );
    let result = SystemRunner.run(&spec, HANG_GUARD).unwrap();
    assert_eq!(result.finish, Finish::Exited(Some(0)));
    assert_eq!(result.stdout.len(), OUTPUT_CAP);
    assert!(result.truncated);
}

#[test]
fn a_program_that_does_not_exist_is_a_spawn_error() {
    let spec = CommandSpec {
        program: "/nonexistent/crabrandr-hook".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    assert!(SystemRunner.run(&spec, HANG_GUARD).is_err());
}

/// Whether a process is gone: it does not exist, or it is a zombie nobody reaped.
fn is_gone(pid: u32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid as i32) else {
        return true;
    };
    if rustix::process::test_kill_process(pid).is_err() {
        return true;
    }
    fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))
        .ok()
        .and_then(|stat| {
            stat.rsplit(')')
                .next()
                .map(|rest| rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Kills the process whose pid a test script wrote to `pidfile`, when the test ends (also
/// when it fails), so no `sleep` outlives a test.
struct KillPidOnDrop(std::path::PathBuf);

impl Drop for KillPidOnDrop {
    fn drop(&mut self) {
        let pid = fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .and_then(rustix::process::Pid::from_raw);
        if let Some(pid) = pid {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

#[test]
fn a_background_child_holding_the_pipes_does_not_hold_up_the_hook() {
    if !sh_available() {
        eprintln!("skipped: no /bin/sh");
        return;
    }
    let dir = TempDir::new();
    let pidfile = dir.path().join("bg.pid");
    let _cleanup = KillPidOnDrop(pidfile.clone());
    // The shell exits at once; its `sleep` inherits stdout and stderr and keeps them open.
    let spec = real_spec(
        &format!(
            "echo partial; echo warn >&2; sleep 600 & echo $! > '{}'",
            pidfile.display()
        ),
        &[],
    );
    let start = Instant::now();
    let result = SystemRunner.run(&spec, HANG_GUARD).unwrap();
    let took = start.elapsed();
    assert_eq!(result.finish, Finish::Exited(Some(0)));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "partial\n");
    assert_eq!(String::from_utf8_lossy(&result.stderr), "warn\n");
    // The bound is OUTPUT_GRACE; allow a slow machine a wide margin, far below the sleep.
    assert!(
        took < OUTPUT_GRACE + Duration::from_secs(10),
        "took {took:?}"
    );
}

#[test]
fn a_timeout_kills_the_whole_process_tree() {
    if !sh_available() || !std::path::Path::new("/proc/self/stat").exists() {
        eprintln!("skipped: needs /bin/sh and /proc");
        return;
    }
    let dir = TempDir::new();
    let pidfile = dir.path().join("grandchild.pid");
    // The hook starts a background child (a second process in the same group) and waits.
    let script = dir.path().join("hook.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 600 &\necho $! > '{}'\nwait\n",
            pidfile.display()
        ),
    )
    .unwrap();
    let _cleanup = KillPidOnDrop(pidfile.clone());
    let spec = CommandSpec {
        program: "/bin/sh".into(),
        args: vec![script.display().to_string()],
        env: BTreeMap::new(),
    };

    // Generous for a script that only forks once; the assertion is on what the kill did.
    let result = SystemRunner.run(&spec, Duration::from_secs(3)).unwrap();
    assert_eq!(result.finish, Finish::TimedOut);

    let pid: u32 = fs::read_to_string(&pidfile)
        .expect("the hook script did not get to start its child within the timeout")
        .trim()
        .parse()
        .unwrap();
    // The kill was sent before `run` returned; allow the system a bounded moment to
    // finish the child off.
    let start = Instant::now();
    while !is_gone(pid) {
        assert!(
            start.elapsed() < HANG_GUARD,
            "the background child {pid} of a timed-out hook is still running"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn without_a_process_descriptor_the_exit_is_noticed_while_a_background_child_holds_the_pipes() {
    if !sh_available() || !std::path::Path::new("/proc/self/stat").exists() {
        eprintln!("skipped: needs /bin/sh and /proc");
        return;
    }
    let dir = TempDir::new();
    let pidfile = dir.path().join("bg.pid");
    let _cleanup = KillPidOnDrop(pidfile.clone());
    // The shell exits at once; its `sleep` inherits both pipes and keeps them open.
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("sleep 600 & echo $! > '{}'", pidfile.display()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = rustix::process::Pid::from_raw(child.id() as i32);
    let mut stdout = Capture::new(child.stdout.take());
    let mut stderr = Capture::new(child.stderr.take());

    let start = Instant::now();
    // No pidfd: only the short wake-up can notice the exit. A far deadline shows that the
    // exit, not the timeout, ends the wait.
    let finish = await_finish(
        &mut child,
        group,
        None,
        (&mut stdout, &mut stderr),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(finish, Finish::Exited(Some(0)));
    // The background `sleep` still holds both pipes: the exit was noticed without them
    // closing, which is what the short wake-up is for.
    assert!(
        !stdout.is_closed() && !stderr.is_closed(),
        "the pipes were closed when the exit was noticed"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "took {:?}",
        start.elapsed()
    );
}

/// A process whose wait fails.
struct FailingWait;

impl TryWait for FailingWait {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Err(io::Error::other("the wait failed"))
    }
}

#[test]
fn if_waiting_for_the_process_fails_its_group_is_killed_before_the_error_is_returned() {
    if !sh_available() || !std::path::Path::new("/proc/self/stat").exists() {
        eprintln!("skipped: needs /bin/sh and /proc");
        return;
    }
    let dir = TempDir::new();
    let pidfile = dir.path().join("child.pid");
    let _cleanup = KillPidOnDrop(pidfile.clone());
    // A real process in its own group; the pid is the group id. `exec` keeps it the one pid.
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("echo $$ > '{}'; exec sleep 600", pidfile.display()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();
    let group = rustix::process::Pid::from_raw(pid as i32);
    let mut stdout = Capture::new(child.stdout.take());
    let mut stderr = Capture::new(child.stderr.take());

    let error = await_finish(
        &mut FailingWait,
        group,
        None,
        (&mut stdout, &mut stderr),
        Instant::now() + HANG_GUARD,
    )
    .expect_err("the failed wait must be an error");
    assert_eq!(error.to_string(), "the wait failed");

    // The kill was sent before the error came back; allow the system a bounded moment.
    let start = Instant::now();
    while !is_gone(pid) {
        assert!(
            start.elapsed() < HANG_GUARD,
            "the process {pid} is still running after the wait failed"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Reap our child so no zombie is left.
    let _ = child.wait();
}

/// Set in the environment of the re-run test binary, see below.
const HELPER_MARKER: &str = "CRABRANDR_HOOKS_TEST_HELPER";
const HELPER_NAME: &str = "hooks::tests::helper_runs_a_real_hook_in_the_environment_it_is_given";

/// Not a test of its own: the child half of
/// `a_non_utf8_environment_value_does_not_panic_the_real_hook_path`. Run normally it does
/// nothing; re-run with [`HELPER_MARKER`] set it runs a real hook through the real `run`,
/// which reads the real process environment.
#[test]
fn helper_runs_a_real_hook_in_the_environment_it_is_given() {
    if std::env::var_os(HELPER_MARKER).is_none() {
        return;
    }
    let exec = HookExec::new(
        hooks(&["/bin/sh -c 'exit 0'"], &[]),
        HANG_GUARD,
        Box::new(SystemRunner),
    );
    let fingerprint = Fingerprint::new("fp");
    let outcomes = exec.run(HookEvent::PreApply, None, context(&fingerprint));
    assert_eq!(statuses(&outcomes), [HookStatus::Succeeded]);
}

#[test]
fn a_non_utf8_environment_value_does_not_panic_the_real_hook_path() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    if !sh_available() {
        eprintln!("skipped: no /bin/sh");
        return;
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        // An allowed name with a value that is not UTF-8, and a name that is not UTF-8.
        .env("HOME", OsString::from_vec(vec![b'/', 0xff, 0xfe]))
        .env(std::ffi::OsStr::from_bytes(&[b'X', 0xfd]), "v");
    run_helper(command, HELPER_NAME, HELPER_MARKER);
}

/// Set in the environment of the re-run test binary, see below.
const SIGCHLD_MARKER: &str = "CRABRANDR_HOOKS_TEST_SIGCHLD_IGNORED";
const SIGCHLD_HELPER_NAME: &str =
    "hooks::tests::helper_runs_hooks_while_sigchld_was_inherited_as_ignored";

/// Whether SIGCHLD (signal 17) is ignored in this process, from `SigIgn` in `/proc`.
fn sigchld_is_ignored() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))
                .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        })
        .is_some_and(|mask| mask & (1 << (17 - 1)) != 0)
}

/// Not a test of its own: the child half of
/// `hooks_report_correctly_when_sigchld_is_inherited_as_ignored`. Run normally it does
/// nothing; re-run with SIGCHLD ignored it runs real hooks after the reset.
#[test]
fn helper_runs_hooks_while_sigchld_was_inherited_as_ignored() {
    if std::env::var_os(SIGCHLD_MARKER).is_none() {
        return;
    }
    assert!(sigchld_is_ignored(), "SIGCHLD is not ignored in the helper");

    // An exit code, with its output. The first hook of the process, run from inside a tokio
    // runtime as the daemon does: the runner resets SIGCHLD itself, nothing else does.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime
        .block_on(async {
            SystemRunner.run(
                &real_spec("echo out; echo err >&2; exit 3", &[]),
                HANG_GUARD,
            )
        })
        .expect("a hook that exits with a code is a result, not a spawn error");
    assert_eq!(result.finish, Finish::Exited(Some(3)));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "out\n");
    assert_eq!(String::from_utf8_lossy(&result.stderr), "err\n");
    assert!(!sigchld_is_ignored(), "the runner left SIGCHLD ignored");

    // Success leaves a background child of the hook alone.
    let dir = TempDir::new();
    let pidfile = dir.path().join("bg.pid");
    let _cleanup = KillPidOnDrop(pidfile.clone());
    let result = SystemRunner
        .run(
            &real_spec(
                &format!(
                    "sleep 600 >/dev/null 2>&1 & echo $! > '{}'",
                    pidfile.display()
                ),
                &[],
            ),
            HANG_GUARD,
        )
        .expect("a hook that exits 0 is a result, not a spawn error");
    assert_eq!(result.finish, Finish::Exited(Some(0)));
    let pid: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!is_gone(pid), "the background child {pid} was killed");

    // A hook that runs too long is reported as timed out, in time.
    let start = Instant::now();
    let result = SystemRunner
        .run(&real_spec("sleep 600", &[]), Duration::from_millis(300))
        .expect("a timed-out hook is a result, not a spawn error");
    assert_eq!(result.finish, Finish::TimedOut);
    assert!(start.elapsed() < HANG_GUARD, "took {:?}", start.elapsed());
}

#[test]
fn hooks_report_correctly_when_sigchld_is_inherited_as_ignored() {
    assert!(
        sh_available()
            && std::path::Path::new("/usr/bin/env").exists()
            && std::path::Path::new("/proc/self/status").exists(),
        "this test needs /bin/sh, /usr/bin/env and /proc"
    );
    // Ignoring a signal is inherited across exec, so the test binary is re-run through an
    // `env` that ignores SIGCHLD: this process's own disposition stays untouched.
    let mut env = Command::new("/usr/bin/env");
    env.arg("--ignore-signal=CHLD")
        .arg(std::env::current_exe().unwrap());
    run_helper(env, SIGCHLD_HELPER_NAME, SIGCHLD_MARKER);
}

/// Reads `pipe` to its end on a thread of its own.
fn read_in_background(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        text
    })
}

/// Set in the environment of the re-run test binary, see below.
const LOUD_MARKER: &str = "CRABRANDR_HOOKS_TEST_LOUD";

/// Child half of `a_helper_that_fails_with_a_long_message_is_not_taken_for_a_hang`.
#[test]
fn helper_fails_with_a_long_message() {
    if std::env::var_os(LOUD_MARKER).is_none() {
        return;
    }
    // Far more than a pipe holds, on both streams.
    let long = "x".repeat(1 << 20);
    println!("{long}");
    panic!("{long}");
}

#[test]
fn a_helper_that_fails_with_a_long_message_is_not_taken_for_a_hang() {
    let failure = std::panic::catch_unwind(|| {
        run_helper(
            Command::new(std::env::current_exe().unwrap()),
            "hooks::tests::helper_fails_with_a_long_message",
            LOUD_MARKER,
        );
    })
    .expect_err("a failing helper must fail the test");
    let message = failure.downcast_ref::<String>().map_or("", String::as_str);
    assert!(message.starts_with("the helper failed"), "{:.200}", message);
    assert!(message.len() > 2 << 20, "the output is cut short");
}

/// Runs the helper test `name` of this test binary with `marker` set, through `command`,
/// which ends with the path of the binary, and fails if the helper did not pass.
fn run_helper(mut command: Command, name: &str, marker: &str) {
    let mut child = command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(marker, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Read while the child runs: one with more to say than a pipe holds (a long panic
    // message) would otherwise block on the full pipe and look like a hang.
    let out = read_in_background(child.stdout.take().unwrap());
    let err = read_in_background(child.stderr.take().unwrap());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > HANG_GUARD * 2 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the re-run test binary did not finish");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let out = out.join().unwrap();
    let err = err.join().unwrap();
    assert!(
        status.code() != Some(125),
        "`env --ignore-signal` is missing (exit status 125): this test needs GNU coreutils \
         8.31 or newer:\n{out}\n{err}"
    );
    assert!(
        status.success(),
        "the helper failed ({status}):\n{out}\n{err}"
    );
    assert!(
        out.contains("1 passed"),
        "the helper did not run:\n{out}\n{err}"
    );
}

/// Set in the environment of the re-run test binary, see `run_with_few_descriptors`.
const FEW_FDS_MARKER: &str = "CRABRANDR_HOOKS_TEST_FEW_DESCRIPTORS";

/// Re-runs the helper test `name` in a child that has SIGCHLD ignored and at most 32 file
/// descriptors. This process's own limit and disposition stay untouched.
fn run_with_few_descriptors(name: &str) {
    assert!(
        sh_available()
            && std::path::Path::new("/usr/bin/env").exists()
            && std::path::Path::new("/proc/self/status").exists(),
        "this test needs /bin/sh, /usr/bin/env and /proc"
    );
    let mut shell = Command::new("/bin/sh");
    shell
        .args([
            "-c",
            r#"ulimit -n 32 && exec /usr/bin/env --ignore-signal=CHLD "$0" "$@""#,
        ])
        .arg(std::env::current_exe().unwrap());
    run_helper(shell, name, FEW_FDS_MARKER);
}

/// Opens files until the process has no descriptor left. Dropping one frees one.
fn use_up_descriptors() -> Vec<fs::File> {
    let mut files = Vec::new();
    loop {
        match fs::File::open("/dev/null") {
            Ok(file) => files.push(file),
            Err(error) => {
                assert_eq!(
                    error.raw_os_error(),
                    Some(rustix::io::Errno::MFILE.raw_os_error()),
                    "{error}"
                );
                return files;
            }
        }
        assert!(files.len() < 64, "the descriptor limit is not low");
    }
}

/// One hook run with the real runner, as an apply does it.
fn run_real_hook() -> HookStatus {
    let exec = HookExec::new(
        hooks(&["/bin/sh -c 'exit 0'"], &[]),
        HANG_GUARD,
        Box::new(SystemRunner),
    );
    let fingerprint = Fingerprint::new("test");
    let outcomes = exec.run(HookEvent::PreApply, None, context(&fingerprint));
    statuses(&outcomes).remove(0)
}

/// Child half of `a_failed_sigchld_reset_is_tried_again_for_the_next_hook`.
#[test]
fn helper_runs_a_hook_without_descriptors_then_with_them() {
    if std::env::var_os(FEW_FDS_MARKER).is_none() {
        return;
    }
    let files = use_up_descriptors();
    let status = run_real_hook();
    assert!(
        matches!(&status, HookStatus::SpawnFailed(why) if why.starts_with("could not reset SIGCHLD")),
        "{status:?}"
    );
    drop(files);
    assert!(sigchld_is_ignored(), "the failed reset changed SIGCHLD");
    assert_eq!(run_real_hook(), HookStatus::Succeeded);
    assert!(!sigchld_is_ignored(), "the reset was not tried again");
}

#[test]
fn a_failed_sigchld_reset_is_tried_again_for_the_next_hook() {
    run_with_few_descriptors("hooks::tests::helper_runs_a_hook_without_descriptors_then_with_them");
}

/// Child half of `a_successful_sigchld_reset_is_not_done_again`. Without a free descriptor
/// a reset cannot be done, so one that succeeds now was remembered.
#[test]
fn helper_asks_for_the_reset_again_without_descriptors() {
    if std::env::var_os(FEW_FDS_MARKER).is_none() {
        return;
    }
    assert_eq!(run_real_hook(), HookStatus::Succeeded);
    let _files = use_up_descriptors();
    ensure_sigchld_reset().expect("the successful reset was not remembered");
}

#[test]
fn a_successful_sigchld_reset_is_not_done_again() {
    run_with_few_descriptors("hooks::tests::helper_asks_for_the_reset_again_without_descriptors");
}

/// Child half of `a_panic_in_the_sigchld_reset_leaves_the_hook_not_started`. How many
/// descriptors tokio takes before it creates the socket pair is its own business, so they
/// are freed one at a time until a hook runs: one of the steps is the one that panics.
#[test]
fn helper_frees_descriptors_one_by_one_until_a_hook_runs() {
    if std::env::var_os(FEW_FDS_MARKER).is_none() {
        return;
    }
    let mut files = use_up_descriptors();
    let mut panics = 0;
    loop {
        // Returning at all shows that nothing unwound out of the hook run.
        match run_real_hook() {
            HookStatus::Succeeded => break,
            HookStatus::SpawnFailed(why) => {
                if why.starts_with("could not reset SIGCHLD: it panicked: ") {
                    assert!(why.contains("UnixStream"), "{why}");
                    panics += 1;
                }
            }
            status => panic!("unexpected: {status:?}"),
        }
        assert!(
            files.pop().is_some(),
            "no hook ran with all descriptors free"
        );
    }
    assert!(panics > 0, "no step made the reset panic");
    assert!(!sigchld_is_ignored(), "the reset did not happen");
}

#[test]
fn a_panic_in_the_sigchld_reset_leaves_the_hook_not_started() {
    run_with_few_descriptors("hooks::tests::helper_frees_descriptors_one_by_one_until_a_hook_runs");
}
