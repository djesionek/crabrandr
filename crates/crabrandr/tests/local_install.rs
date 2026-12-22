//! Runs `dist/local.sh` against a home directory of its own. `cargo`, `systemctl` and
//! `i3-msg` are stand-ins, and the script's `PATH` holds nothing but them and links to the
//! basic tools it needs, so the real ones cannot be reached. Nothing is built, started or
//! written outside the test's scratch directory.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const STAND_INS: [&str; 3] = ["cargo", "systemctl", "i3-msg"];
const TOOLS: [&str; 13] = [
    "awk", "cat", "cksum", "cmp", "cp", "dd", "dirname", "id", "mkdir", "mktemp", "mv", "rm",
    "rmdir",
];
const MORE_TOOLS: [&str; 3] = ["sed", "tail", "wc"];

const CARGO: &str = r#"#!/bin/sh
echo "cargo $*" >>"$LOG"
verb=$1
shift
root= path= package=
while [ $# -gt 0 ]; do
    case $1 in
    --root) root=$2; shift ;;
    --path) path=$2; shift ;;
    --locked) ;;
    *) package=$1 ;;
    esac
    shift
done
if [ "$verb" = install ]; then
    package=${path##*/}
    [ "$package" != "${FAIL_CARGO:-}" ] || exit 101
    mkdir -p "$root/bin"
    printf '%s %s\n' "$package" "${BUILD:-1}" >"$root/bin/$package"
    echo "$package" >>"$root/.crates.toml"
else
    [ "$package" != "${FAIL_CARGO:-}" ] || exit 101
    rm "$root/bin/$package"
fi
"#;

const SYSTEMCTL: &str = r#"#!/bin/sh
echo "systemctl $*" >>"$LOG"
case $2 in
is-active)
    if [ -e "$STATE/active" ]; then echo active; else echo inactive; exit 3; fi ;;
is-enabled)
    if [ -e "$STATE/enabled" ]; then echo enabled; else echo disabled; exit 1; fi ;;
stop)
    [ -z "${FAIL_STOP:-}" ] || exit 1
    rm -f "$STATE/active" ;;
disable) rm -f "$STATE/enabled" ;;
esac
"#;

const I3_MSG: &str = "#!/bin/sh\necho \"i3-msg $*\" >>\"$LOG\"\n";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn shipped(file: &str) -> String {
    fs::read_to_string(root().join("dist").join(file)).unwrap()
}

fn find_tool(name: &str) -> PathBuf {
    ["/usr/bin", "/bin"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.exists())
        .unwrap_or_else(|| panic!("no {name}"))
}

/// A home with a space in its name, the stand-ins, and the log of what they were asked.
struct Home {
    scratch: PathBuf,
    extra: Vec<(&'static str, String)>,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

impl Home {
    fn new(name: &str) -> Self {
        let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("local {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        for dir in ["home", "path", "state", "run", "tmp"] {
            fs::create_dir_all(scratch.join(dir)).unwrap();
        }
        for (name, text) in STAND_INS.iter().zip([CARGO, SYSTEMCTL, I3_MSG]) {
            let path = scratch.join("path").join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for name in TOOLS.iter().chain(&MORE_TOOLS) {
            symlink(find_tool(name), scratch.join("path").join(name)).unwrap();
        }
        Self {
            scratch,
            extra: Vec::new(),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.scratch.join("home").join(relative)
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn set_state(&self, name: &str) {
        fs::write(self.scratch.join("state").join(name), "").unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.scratch.join("log")).unwrap_or_default()
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let home = self.scratch.join("home");
        command
            .env_clear()
            .current_dir(&self.scratch)
            .env("PATH", self.scratch.join("path"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", self.scratch.join("run"))
            .env("CARGO_HOME", home.join(".cargo"))
            .env("TMPDIR", self.scratch.join("tmp"))
            .env("LOG", self.scratch.join("log"))
            .env("STATE", self.scratch.join("state"));
        for (key, value) in &self.extra {
            command.env(key, value);
        }
        command
    }

    /// Fails before the script runs unless it can only find the stand-ins, and every
    /// directory it may write to is inside the scratch directory.
    fn check_isolation(&self, command: &Command) {
        for (key, value) in command.get_envs() {
            let key = key.to_str().unwrap();
            if key == "PATH" || key == "HOME" || key.ends_with("_HOME") || key.ends_with("_DIR") {
                let value = Path::new(value.unwrap());
                // A relative value counts from the working directory, the scratch one.
                assert!(
                    !value.as_os_str().is_empty()
                        && (value.starts_with(&self.scratch) || value.is_relative()),
                    "{key} leaves the scratch directory"
                );
            }
        }
        for name in STAND_INS {
            let found = self
                .command("/bin/sh")
                .args(["-c", "command -v \"$1\"", "sh", name])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&found.stdout).trim_end(),
                self.scratch.join("path").join(name).to_str().unwrap(),
                "{name} is not the stand-in"
            );
        }
    }

    fn run_with_input(&self, args: &[&str], input: &str) -> (Output, String) {
        let mut command = self.command("/bin/sh");
        command
            .arg(root().join("dist/local.sh"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.check_isolation(&command);
        let mut child = command.spawn().unwrap();
        // The script may end without reading.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out, text)
    }

    /// Runs the script, which must succeed, and gives what it printed.
    fn run(&self, args: &[&str]) -> String {
        let (out, text) = self.run_with_input(args, "");
        assert!(out.status.success(), "{args:?}: {text}");
        text
    }

    /// Every file and link of the home with its contents, and every directory.
    fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        fn walk(dir: &Path, into: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let kind = fs::symlink_metadata(&path).unwrap().file_type();
                let text = if kind.is_symlink() {
                    format!("link to {:?}", fs::read_link(&path).unwrap())
                } else if kind.is_dir() {
                    walk(&path, into);
                    "directory".to_owned()
                } else {
                    fs::read_to_string(&path).unwrap()
                };
                into.insert(path, text);
            }
        }
        let mut files = BTreeMap::new();
        walk(&self.scratch.join("home"), &mut files);
        files
    }
}

const UNIT: &str = ".config/systemd/user/crabrandr.service";
const DESKTOP: &str = ".local/share/applications/crabrandr.desktop";
const PAGE: &str = ".local/share/man/man1/crabrandr.1";
const PROGRAM: &str = ".cargo/bin/crabrandr";
const GUI: &str = ".cargo/bin/crabrandr-gui";
const I3: &str = ".config/i3/config";
const LINE: &str = "exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service";

fn block() -> String {
    format!("# >>> crabrandr >>> added by dist/local.sh\n{LINE}\n# <<< crabrandr <<<\n")
}

fn user_files(home: &Home) {
    home.write(".config/crabrandr/config.toml", "tray = false\n");
    home.write(".local/state/crabrandr/windows.json", "{}\n");
}

#[test]
fn install_puts_everything_in_place_and_uninstall_takes_it_away_again() {
    let home = Home::new("round trip");
    user_files(&home);
    home.write(I3, "set $mod Mod4\n");
    let before = home.snapshot();

    let text = home.run(&["install"]);
    assert!(text.contains(LINE), "{text}");
    assert_eq!(home.read(I3), "set $mod Mod4\n");
    assert_eq!(home.read(PROGRAM), "crabrandr 1\n");
    assert_eq!(home.read(GUI), "crabrandr-gui 1\n");
    assert_eq!(home.read(DESKTOP), shipped("desktop/crabrandr.desktop"));
    for page in fs::read_dir(root().join("dist/man")).unwrap() {
        let name = page.unwrap().file_name().into_string().unwrap();
        assert_eq!(
            home.read(&format!(".local/share/man/man1/{name}")),
            shipped(&format!("man/{name}"))
        );
    }
    let exec = format!("ExecStart=\"{}\" daemon", home.path(PROGRAM).display());
    assert_eq!(
        home.read(UNIT),
        shipped("systemd/crabrandr.service").replace("ExecStart=/usr/bin/crabrandr daemon", &exec)
    );
    let log = home.log();
    assert!(log.contains("cargo install --locked --root"), "{log}");
    assert!(log.contains("daemon-reload"), "{log}");
    for never in ["try-restart", " start ", " enable ", "i3-msg"] {
        assert!(!log.contains(never), "{never}: {log}");
    }

    let text = home.run(&["uninstall"]);
    assert!(text.contains("kept your files in"), "{text}");
    let mut after = home.snapshot();
    // Cargo's own directory stays, with its record.
    after.retain(|path, _| !path.starts_with(home.path(".cargo")));
    assert_eq!(after, before);
    assert!(!home.path(PROGRAM).exists() && !home.path(GUI).exists());
}

#[test]
fn install_again_updates_and_restarts_only_a_running_daemon() {
    let mut home = Home::new("update");
    home.run(&["install"]);
    assert!(!home.log().contains("try-restart"));

    home.set_state("active");
    home.extra.push(("BUILD", "2".to_owned()));
    home.run(&["install"]);
    assert_eq!(home.read(PROGRAM), "crabrandr 2\n");
    assert!(
        home.log()
            .contains("systemctl --user try-restart crabrandr.service")
    );
}

#[test]
fn an_unchanged_file_of_an_older_version_is_replaced_or_removed() {
    let home = Home::new("older");
    home.run(&["install"]);
    let record = ".local/share/crabrandr-local/installed";
    let old = "an older page\n";
    let gone = ".local/share/man/man1/crabrandr-gone.1";
    home.write(PAGE, old);
    home.write(gone, old);
    let sum = home
        .command("/bin/sh")
        .args(["-c", "cksum <\"$1\"", "sh"])
        .arg(home.path(PAGE))
        .output()
        .unwrap();
    let sum = String::from_utf8(sum.stdout).unwrap();
    let mut text: String = home
        .read(record)
        .lines()
        .filter(|l| !l.ends_with("/crabrandr.1"))
        .map(|l| format!("{l}\n"))
        .collect();
    for file in [PAGE, gone] {
        text += &format!("file\t{}\t{}\n", sum.trim_end(), home.path(file).display());
    }
    home.write(record, &text);

    home.run(&["install"]);
    assert_eq!(home.read(PAGE), shipped("man/crabrandr.1"));
    assert!(!home.path(gone).exists());
}

#[test]
fn changed_files_are_neither_overwritten_nor_deleted() {
    let home = Home::new("changed");
    home.run(&["install"]);
    let changed = [UNIT, DESKTOP, PAGE];
    for file in changed {
        home.write(file, "mine\n");
    }
    let text = home.run(&["install"]);
    for file in changed {
        assert_eq!(home.read(file), "mine\n");
        assert!(
            text.contains(&format!("kept {}", home.path(file).display())),
            "{text}"
        );
    }
    let text = home.run(&["uninstall"]);
    for file in changed {
        assert_eq!(home.read(file), "mine\n");
        assert!(
            text.contains(&format!("kept {}", home.path(file).display())),
            "{text}"
        );
    }
    assert!(!home.path(PROGRAM).exists());
}

#[test]
fn a_linked_unit_stays_a_link_and_its_target_is_left_alone() {
    let home = Home::new("linked unit");
    home.write("dotfiles/unit", &shipped("systemd/crabrandr.service"));
    fs::create_dir_all(home.path(".config/systemd/user")).unwrap();
    symlink(home.path("dotfiles/unit"), home.path(UNIT)).unwrap();
    for command in ["install", "uninstall"] {
        home.run(&[command]);
        assert!(fs::symlink_metadata(home.path(UNIT)).unwrap().is_symlink());
        assert_eq!(
            home.read("dotfiles/unit"),
            shipped("systemd/crabrandr.service")
        );
    }
    // A link to nothing, as an unmounted dotfiles directory leaves: not written through.
    fs::remove_file(home.path("dotfiles/unit")).unwrap();
    home.run(&["install"]);
    assert!(!home.path("dotfiles/unit").exists());
    assert!(fs::symlink_metadata(home.path(UNIT)).unwrap().is_symlink());
}

#[test]
fn a_manual_install_is_taken_over_and_uninstalled() {
    let home = Home::new("by hand");
    let unit = shipped("systemd/crabrandr.service")
        .replace("/usr/bin/crabrandr", "%h/.cargo/bin/crabrandr");
    home.write(UNIT, &unit);
    home.write(PAGE, &shipped("man/crabrandr.1"));
    home.write(PROGRAM, "by hand\n");
    home.set_state("enabled");

    // Without the script's record.
    home.run(&["uninstall"]);
    assert!(!home.path(UNIT).exists() && !home.path(PAGE).exists());
    assert!(!home.path(PROGRAM).exists());
    assert!(
        home.log()
            .contains("systemctl --user disable crabrandr.service")
    );

    // Parts missing: nothing to do is not an error.
    home.run(&["uninstall"]);
    home.write(UNIT, &unit);
    home.run(&["install"]);
    assert!(
        home.read(UNIT)
            .contains(&format!("\"{}\"", home.path(PROGRAM).display()))
    );
    fs::remove_file(home.path(DESKTOP)).unwrap();
    fs::remove_file(home.path(PROGRAM)).unwrap();
    home.run(&["uninstall"]);
    assert!(!home.path(UNIT).exists() && !home.path(GUI).exists());
}

#[test]
fn a_failed_build_changes_nothing_that_was_installed() {
    for failing in ["crabrandr", "crabrandr-gui"] {
        let mut home = Home::new(&format!("failed {failing}"));
        home.run(&["install", "--i3"]);
        home.write(PAGE, "mine\n");
        home.set_state("active");
        let before = home.snapshot();
        home.extra.push(("BUILD", "2".to_owned()));
        home.extra.push(("FAIL_CARGO", failing.to_owned()));
        let (out, text) = home.run_with_input(&["install"], "");
        assert!(!out.status.success(), "{text}");
        assert_eq!(home.snapshot(), before, "{failing}");
        assert!(!home.log().contains("try-restart"));
    }
}

#[test]
fn a_failed_first_build_leaves_no_program() {
    let mut home = Home::new("first failed");
    home.extra.push(("FAIL_CARGO", "crabrandr-gui".to_owned()));
    let (out, _) = home.run_with_input(&["install"], "");
    assert!(!out.status.success());
    assert!(!home.path(PROGRAM).exists() && !home.path(UNIT).exists());
}

#[test]
fn a_dry_run_changes_nothing() {
    let home = Home::new("dry");
    user_files(&home);
    home.write(I3, "set $mod Mod4");
    let before = home.snapshot();
    let text = home.run(&["install", "--i3", "--dry-run"]);
    assert!(
        text.contains("would add the crabrandr autostart block"),
        "{text}"
    );
    assert!(text.contains("would write"), "{text}");
    assert_eq!(home.snapshot(), before);
    assert_eq!(home.log(), "");

    home.run(&["install", "--i3"]);
    home.set_state("active");
    home.set_state("enabled");
    let (before, log) = (home.snapshot(), home.log());
    let text = home.run(&["uninstall", "--purge", "--dry-run"]);
    for would in [
        "would stop the daemon",
        "would remove the crabrandr autostart",
        "would remove",
    ] {
        assert!(text.contains(would), "{would}: {text}");
    }
    home.run(&["install", "--i3", "--dry-run"]);
    assert_eq!(home.snapshot(), before);
    let asked = home.log()[log.len()..].to_owned();
    assert!(
        asked
            .lines()
            .all(|l| l.contains(" is-active ") || l.contains(" is-enabled ")),
        "{asked}"
    );
}

#[test]
fn the_i3_block_is_added_once_and_removed_exactly() {
    for (name, config) in [
        ("newline", "set $mod Mod4\n"),
        ("no newline", "set $mod Mod4"),
        ("empty", ""),
    ] {
        let home = Home::new(&format!("i3 {name}"));
        home.write(I3, config);
        home.run(&["install", "--i3"]);
        let newline = if name == "no newline" { "\n" } else { "" };
        let added = format!("{config}{newline}{}", block());
        assert_eq!(home.read(I3), added, "{name}");
        assert_eq!(home.read(".config/i3/config.crabrandr-backup"), config);
        home.run(&["install", "--i3"]);
        assert_eq!(home.read(I3), added, "{name}");
        assert!(!home.path(".config/i3/config.crabrandr-backup.1").exists());
        home.run(&["uninstall"]);
        assert_eq!(home.read(I3), config, "{name}");
    }
}

#[test]
fn lines_after_the_block_survive_its_removal() {
    let home = Home::new("i3 after");
    home.write(I3, "a");
    home.run(&["install", "--i3"]);
    home.write(I3, &format!("{}b", home.read(I3)));
    home.run(&["uninstall"]);
    assert_eq!(home.read(I3), "a\nb");
}

#[test]
fn a_linked_i3_config_stays_a_link() {
    let home = Home::new("i3 link");
    home.write("dotfiles/i3", "a\n");
    fs::create_dir_all(home.path(".config/i3")).unwrap();
    symlink(home.path("dotfiles/i3"), home.path(I3)).unwrap();
    home.run(&["install", "--i3"]);
    assert!(fs::symlink_metadata(home.path(I3)).unwrap().is_symlink());
    assert_eq!(home.read("dotfiles/i3"), format!("a\n{}", block()));
    home.run(&["uninstall"]);
    assert!(fs::symlink_metadata(home.path(I3)).unwrap().is_symlink());
    assert_eq!(home.read("dotfiles/i3"), "a\n");
}

#[test]
fn an_i3_config_that_must_not_be_touched_is_left_alone() {
    let marker = "# >>> crabrandr >>> added by dist/local.sh\n";
    let cases = [
        (
            "own exec",
            "exec --no-startup-id crabrandr daemon\n".to_owned(),
        ),
        ("own unit", format!("{LINE}\n")),
        (
            "own path",
            "exec_always \"/opt/x y/crabrandr\" daemon\n".to_owned(),
        ),
        (
            "continued",
            "exec --no-startup-id \\\n  crabrandr daemon\n".to_owned(),
        ),
        ("start only", format!("{marker}a\n")),
        ("end only", "# <<< crabrandr <<<\n".to_owned()),
        (
            "edited",
            format!("{marker}exec true\n# <<< crabrandr <<<\n"),
        ),
        ("backslash", "set $a b \\\n".to_owned()),
    ];
    for (name, config) in cases {
        let home = Home::new(&format!("i3 {name}"));
        home.write(I3, &config);
        let text = home.run(&["install", "--i3"]);
        assert_eq!(home.read(I3), config, "{name}");
        assert!(text.contains("alone"), "{name}: {text}");
        home.run(&["uninstall"]);
        assert_eq!(home.read(I3), config, "{name}");
    }
}

#[test]
fn a_chooser_binding_is_not_an_autostart() {
    let home = Home::new("i3 chooser");
    let config = "bindsym $mod+p exec --no-startup-id crabrandr chooser\n# exec crabrandr daemon\n\
                  exec --no-startup-id crabrandr apply desk\nexec crabrandr-gui tray\n";
    home.write(I3, config);
    home.run(&["install", "--i3"]);
    assert_eq!(home.read(I3), format!("{config}{}", block()));
}

#[test]
fn a_read_only_i3_config_is_left_alone() {
    let home = Home::new("i3 read only");
    home.write(I3, "a\n");
    fs::set_permissions(home.path(I3), fs::Permissions::from_mode(0o444)).unwrap();
    let text = home.run(&["install", "--i3"]);
    assert!(text.contains("read-only") && text.contains(LINE), "{text}");
    assert_eq!(home.read(I3), "a\n");
}

#[test]
fn the_i3_config_that_i3_reads_gets_the_block() {
    let home = Home::new("i3 old");
    home.write(".i3/config", "old\n");
    home.run(&["install", "--i3"]);
    assert_eq!(home.read(".i3/config"), format!("old\n{}", block()));
    // Both now: the XDG one wins, and uninstall cleans both.
    home.write(I3, "new\n");
    home.run(&["install", "--i3"]);
    assert_eq!(home.read(I3), format!("new\n{}", block()));
    home.run(&["uninstall"]);
    assert_eq!(home.read(I3), "new\n");
    assert_eq!(home.read(".i3/config"), "old\n");

    let home = Home::new("i3 none");
    let text = home.run(&["install", "--i3"]);
    assert!(text.contains("none is created"), "{text}");
    assert!(!home.path(I3).exists() && !home.path(".i3/config").exists());
}

#[test]
fn purge_asks_and_removes_only_the_two_directories() {
    for (answer, purged) in [("", false), ("n\n", false), ("y\n", true)] {
        let home = Home::new(&format!("purge {}{purged}", answer.trim()));
        user_files(&home);
        home.write(".config/other", "x");
        home.run(&["install"]);
        let (out, text) = home.run_with_input(&["uninstall", "--purge"], answer);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("[y/N]"), "{text}");
        for dir in [".config/crabrandr", ".local/state/crabrandr"] {
            assert_eq!(home.path(dir).exists(), !purged, "{answer:?} {dir}");
        }
        assert_eq!(home.read(".config/other"), "x");
    }
}

#[test]
fn purge_leaves_a_linked_directory() {
    let home = Home::new("purge link");
    home.write("dotfiles/crabrandr/config.toml", "a");
    fs::create_dir_all(home.path(".config")).unwrap();
    symlink(
        home.path("dotfiles/crabrandr"),
        home.path(".config/crabrandr"),
    )
    .unwrap();
    home.run_with_input(&["uninstall", "--purge"], "y\n");
    assert!(home.path(".config/crabrandr").exists());
    assert_eq!(home.read("dotfiles/crabrandr/config.toml"), "a");
}

/// An empty or relative variable must not end up as a directory to delete.
#[test]
fn relative_directories_are_ignored_and_a_relative_home_is_refused() {
    let mut home = Home::new("relative");
    user_files(&home);
    fs::create_dir_all(home.scratch.join("rel/crabrandr")).unwrap();
    home.extra = ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"]
        .map(|key| (key, "rel".to_owned()))
        .into();
    home.run_with_input(&["uninstall", "--purge"], "y\n");
    assert!(home.scratch.join("rel/crabrandr").exists());
    assert!(!home.path(".config/crabrandr").exists());

    user_files(&home);
    home.extra = vec![("HOME", "rel".to_owned())];
    let before = home.snapshot();
    let (out, text) = home.run_with_input(&["uninstall", "--purge"], "y\n");
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("HOME must be"), "{text}");
    assert_eq!(home.snapshot(), before);
}

#[test]
fn uninstall_stops_the_daemon_before_it_removes_anything() {
    let mut home = Home::new("stop");
    home.run(&["install"]);
    home.set_state("active");
    home.extra.push(("FAIL_STOP", "1".to_owned()));
    let before = home.snapshot();
    let (out, text) = home.run_with_input(&["uninstall"], "");
    assert!(!out.status.success(), "{text}");
    assert_eq!(home.snapshot(), before);

    home.extra.clear();
    let start = home.log().len();
    home.run(&["uninstall"]);
    let log = home.log()[start..].to_owned();
    let stop = log
        .find("systemctl --user stop crabrandr.service")
        .expect("stop");
    assert!(
        stop < log.find("cargo uninstall").expect("uninstall"),
        "{log}"
    );
}

#[test]
fn a_program_and_a_daemon_installed_elsewhere_stay() {
    let home = Home::new("elsewhere");
    home.write("elsewhere/bin/crabrandr", "packaged\n");
    home.set_state("active");
    home.run(&["uninstall"]);
    assert_eq!(home.read("elsewhere/bin/crabrandr"), "packaged\n");
    // No unit of the user's own: the running one belongs to a package.
    let log = home.log();
    assert!(
        !log.contains(" stop ") && !log.contains("cargo uninstall"),
        "{log}"
    );
}

#[test]
fn a_program_cargo_cannot_uninstall_is_reported() {
    let mut home = Home::new("foreign");
    home.run(&["install"]);
    home.extra.push(("FAIL_CARGO", "crabrandr".to_owned()));
    let text = home.run(&["uninstall"]);
    assert!(text.contains("cargo could not uninstall it"), "{text}");
    assert!(home.path(PROGRAM).exists() && !home.path(GUI).exists());
}

#[test]
fn the_block_has_the_line_of_the_readme() {
    let readme = fs::read_to_string(root().join("README.md")).unwrap();
    assert!(readme.contains(LINE));
    assert!(readme.contains("dist/local.sh install --i3"));
    assert!(readme.contains("## Uninstalling"));
}

#[test]
fn shellcheck_is_clean() {
    match Command::new("shellcheck")
        .arg(root().join("dist/local.sh"))
        .output()
    {
        Ok(out) => assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("shellcheck is not installed; not checked")
        }
        Err(error) => panic!("{error}"),
    }
}
