//! The daemon's chooser process, with a shell in the place of the graphical program.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use crabrandr::chooser::{OpenChooser, SystemChooser};

/// Only a hang guard.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// A directory of the test's own, removed when the test ends, failed or not.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A chooser that runs `script` in a shell, on the display `display`.
fn shell(script: String, display: &str) -> SystemChooser {
    SystemChooser::new(
        "/bin/sh".into(),
        vec!["-c".into(), script.into()],
        Some(display.into()),
    )
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(HANG_GUARD, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} did not happen"));
}

/// The complete lines of the file.
fn lines(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .map(str::to_owned)
        .collect()
}

/// Gone, reaped too: a zombie still has its directory.
fn gone(pid: &str) -> bool {
    !Path::new("/proc").join(pid).exists()
}

/// Ends the processes written to `started` however the test ends.
struct KillOnDrop<'a>(&'a Path);

impl Drop for KillOnDrop<'_> {
    fn drop(&mut self) {
        for line in lines(self.0) {
            let pid = line.split(' ').next().and_then(|pid| pid.parse().ok());
            if let Some(pid) = pid.and_then(rustix::process::Pid::from_raw)
                && !gone(&pid.to_string())
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

#[tokio::test]
async fn it_starts_on_the_session_display_without_waiting_and_closes_the_earlier_one() {
    let dir = TempDir::new("chooser-starts");
    let started = dir.0.join("started");
    let _kill = KillOnDrop(&started);
    // Its output closed: one that outlives a failed test must not hold the test's pipe.
    let chooser = shell(
        format!(
            "echo \"$$ $DISPLAY\" >> '{}'; exec sleep 30 >/dev/null 2>&1",
            started.display()
        ),
        ":77",
    );

    // Returns while the program runs for half a minute more.
    chooser.open().unwrap();
    until("the first start", || lines(&started).len() == 1).await;
    let first = lines(&started)[0].clone();
    let (first, display) = first.split_once(' ').unwrap();
    assert_eq!(display, ":77");
    assert!(!gone(first));

    chooser.open().unwrap();
    until("the second start", || lines(&started).len() == 2).await;
    until("the first chooser's end", || gone(first)).await;
    let second = lines(&started)[1].split(' ').next().unwrap().to_owned();
    assert!(!gone(&second));

    // The daemon going away leaves the window open.
    drop(chooser);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!gone(&second));
}

#[tokio::test]
async fn a_chooser_that_ends_is_reaped() {
    let dir = TempDir::new("chooser-ends");
    let started = dir.0.join("started");
    let chooser = shell(format!("echo $$ > '{}'; exit 3", started.display()), ":0");
    chooser.open().unwrap();
    until("the start", || !lines(&started).is_empty()).await;
    let pid = lines(&started)[0].clone();
    until("the reaping", || gone(&pid)).await;
}

/// What the daemon logs, from every test of this file.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_chooser_that_fails_is_logged_and_one_that_ends_well_is_not() {
    let log = Log::default();
    let writer = log.clone();
    // For the whole process: a subscriber of one thread can miss a warning whose first
    // use is on another.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    )
    .unwrap();
    let dir = TempDir::new("chooser-fails");
    let started = dir.0.join("started");
    for status in [0, 7] {
        let chooser = shell(
            format!("echo $$ > '{}'; exit {status}", started.display()),
            ":0",
        );
        chooser.open().unwrap();
        if status == 7 {
            until("the warning", || log.text().contains("exit status: 7")).await;
        } else {
            until("the start", || !lines(&started).is_empty()).await;
            let pid = lines(&started)[0].clone();
            until("the reaping", || gone(&pid)).await;
        }
    }
    let text = log.text();
    assert!(text.contains("the chooser failed"), "{text}");
    assert!(!text.contains("exit status: 0"), "{text}");
}

#[tokio::test]
async fn without_a_display_or_a_program_nothing_is_started_and_it_says_why() {
    for display in [None, Some("")] {
        let chooser = SystemChooser::new("/bin/true".into(), Vec::new(), display.map(Into::into));
        let why = chooser.open().unwrap_err();
        assert!(why.contains("no display"), "{why}");
    }
    let dir = TempDir::new("chooser-missing-program");
    let missing = dir.0.join("crabrandr-gui");
    let chooser = SystemChooser::new(missing.clone(), Vec::new(), Some(":0".into()));
    let why = chooser.open().unwrap_err();
    assert!(why.contains(&missing.display().to_string()), "{why}");
}

/// Only an end with success is the user's: Escape, a click on close, or a choice.
#[tokio::test]
async fn how_a_chooser_ended_is_told() {
    let dir = TempDir::new("chooser-end-told");
    for (script, by_user) in [("exit 0", true), ("exit 3", false), ("kill -9 $$", false)] {
        let mut opened = shell(script.to_owned(), ":0").open().unwrap();
        let closed = tokio::time::timeout(HANG_GUARD, opened.closed()).await;
        assert_eq!(closed, Ok(by_user), "{script}");
    }

    // One closed for the next was not closed by the user.
    let started = dir.0.join("started");
    let _kill = KillOnDrop(&started);
    let chooser = shell(
        format!(
            "echo $$ >> '{}'; exec sleep 30 >/dev/null 2>&1",
            started.display()
        ),
        ":0",
    );
    let mut first = chooser.open().unwrap();
    until("the first start", || lines(&started).len() == 1).await;
    let _second = chooser.open().unwrap();
    let closed = tokio::time::timeout(HANG_GUARD, first.closed()).await;
    assert_eq!(closed, Ok(false));
    until("the second start", || lines(&started).len() == 2).await;
}

/// The process group of a process that runs.
fn group(pid: &str) -> String {
    let stat = fs::read_to_string(Path::new("/proc").join(pid).join("stat")).unwrap();
    // After the name in parentheses: state, parent, group.
    let after = stat.rsplit_once(')').unwrap().1;
    after.split_whitespace().nth(2).unwrap().to_owned()
}

#[tokio::test]
async fn it_has_a_process_group_of_its_own() {
    let dir = TempDir::new("chooser-group");
    let started = dir.0.join("started");
    let _kill = KillOnDrop(&started);
    let chooser = shell(
        format!(
            "echo $$ > '{}'; exec sleep 30 >/dev/null 2>&1",
            started.display()
        ),
        ":0",
    );
    chooser.open().unwrap();
    until("the start", || !lines(&started).is_empty()).await;
    let pid = lines(&started)[0].clone();
    assert_eq!(group(&pid), pid);
}

/// What puts it in a scope outside the daemon's service is run first, and becomes it: it
/// gets the program and its arguments, and closing the chooser ends that same process.
#[tokio::test]
async fn it_is_started_through_the_wrapper_and_closed_all_the_same() {
    let dir = TempDir::new("chooser-wrapped");
    let started = dir.0.join("started");
    let wrapped = dir.0.join("wrapped");
    let _kill = KillOnDrop(&started);
    let script = format!(
        "echo $$ >> '{}'; exec sleep 30 >/dev/null 2>&1",
        started.display()
    );
    let wrapper = format!("echo \"$$ $1 $2\" >> '{}'; exec \"$@\"", wrapped.display());
    let chooser = shell(script, ":0").through(
        ["/bin/sh", "-c", &wrapper, "wrapper"]
            .map(Into::into)
            .to_vec(),
    );
    chooser.open().unwrap();
    until("the first start", || lines(&started).len() == 1).await;
    let first = lines(&started)[0].clone();
    assert_eq!(lines(&wrapped), [format!("{first} /bin/sh -c")]);

    chooser.open().unwrap();
    until("the first chooser's end", || gone(&first)).await;
}

#[tokio::test]
async fn a_missing_program_is_said_even_through_a_wrapper() {
    let dir = TempDir::new("chooser-wrapped-missing");
    let missing = dir.0.join("crabrandr-gui");
    let chooser = SystemChooser::new(missing.clone(), Vec::new(), Some(":0".into()))
        .through(vec!["/bin/true".into()]);
    let why = chooser.open().unwrap_err();
    assert!(why.contains(&missing.display().to_string()), "{why}");
}
