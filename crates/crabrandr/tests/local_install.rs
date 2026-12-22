//! Runs `dist/local.sh` against a home directory of its own. `cargo`, `systemctl` and
//! `i3-msg` are stand-ins, and the script's `PATH` holds nothing but them and links to the
//! basic tools it needs, so the real ones cannot be reached. Nothing is built, started or
//! written outside the test's scratch directory.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
};

const STAND_INS: [&str; 3] = ["cargo", "systemctl", "i3-msg"];
const TOOLS: [&str; 13] = [
    "awk", "cat", "cksum", "cmp", "cp", "dd", "dirname", "id", "mkdir", "mktemp", "mv", "rm",
    "rmdir",
];
const MORE_TOOLS: [&str; 4] = ["chmod", "sed", "tail", "wc"];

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
    chmod +x "$root/bin/$package"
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
    unset: Vec<&'static str>,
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
            unset: Vec::new(),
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
        for key in &self.unset {
            command.env_remove(key);
        }
        command
    }

    /// Fails before the script runs unless it can only find the stand-ins, and every
    /// directory it may write to is inside the scratch directory.
    fn check_isolation(&self, command: &Command) {
        // Without a HOME of its own the script must not be started at all.
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "HOME" && value.is_some_and(|v| !v.is_empty())),
            "no HOME"
        );
        for (key, value) in command.get_envs() {
            let key = key.to_str().unwrap();
            if key == "PATH"
                || key == "CARGO_INSTALL_ROOT"
                || key == "HOME"
                || key.ends_with("_HOME")
                || key.ends_with("_DIR")
            {
                let value = Path::new(value.unwrap_or_default());
                // A relative value counts from the working directory, the scratch one; an
                // empty one makes the script take a directory under HOME.
                assert!(
                    (value.starts_with(&self.scratch) || value.is_relative())
                        && !value.components().any(|c| c == Component::ParentDir),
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
                    // The PNG icons are not text.
                    String::from_utf8(fs::read(&path).unwrap())
                        .unwrap_or_else(|binary| format!("{:?}", binary.into_bytes()))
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
const ICONS: [(&str, &str); 4] = [
    (
        "logo.svg",
        ".local/share/icons/hicolor/scalable/apps/crabrandr.svg",
    ),
    (
        "16x16.png",
        ".local/share/icons/hicolor/16x16/apps/crabrandr.png",
    ),
    (
        "24x24.png",
        ".local/share/icons/hicolor/24x24/apps/crabrandr.png",
    ),
    (
        "32x32.png",
        ".local/share/icons/hicolor/32x32/apps/crabrandr.png",
    ),
];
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
    assert_eq!(home.read(DESKTOP), entry(&home.path(GUI)));
    for (source, installed) in ICONS {
        assert_eq!(
            fs::read(home.path(installed)).unwrap(),
            fs::read(root().join("crates/crabrandr-gui/icons").join(source)).unwrap(),
            "{installed}"
        );
    }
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

/// The shipped desktop file with the editor at `program`, which holds nothing that is escaped
/// but perhaps a space.
fn entry(program: &Path) -> String {
    let program = program.to_str().unwrap();
    let exec = if program.contains(' ') {
        format!("\"{program}\"")
    } else {
        program.to_owned()
    };
    with_keys(&exec, program)
}

fn with_keys(exec: &str, try_exec: &str) -> String {
    shipped("desktop/crabrandr.desktop")
        .replace("\nExec=crabrandr-gui\n", &format!("\nExec={exec}\n"))
        .replace(
            "\nTryExec=crabrandr-gui\n",
            &format!("\nTryExec={try_exec}\n"),
        )
}

/// Runs `desktop-file-validate` on the installed entry, where there is one.
fn validate(home: &Home) {
    match Command::new("desktop-file-validate")
        .arg(home.path(DESKTOP))
        .output()
    {
        Ok(out) => assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("desktop-file-validate is not installed; not checked")
        }
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn the_menu_entry_works_without_the_programs_on_path() {
    for (name, root, escaped) in [
        ("plain", "tools", "tools"),
        ("space and percent", "my 50% tools", "my 50%% tools"),
        ("shell characters", "a(b)&c#`d", "a(b)&c#\\\\`d"),
    ] {
        let mut home = Home::new(&format!("menu {name}"));
        home.extra = vec![("CARGO_HOME", home.path(root).display().to_string())];
        home.run(&["install"]);
        let program = home.path(&format!("{root}/bin/crabrandr-gui"));
        let text = home.read(DESKTOP);
        // The scratch directory's own name holds a space, so Exec is always quoted here.
        let exec = home.path(&format!("{escaped}/bin/crabrandr-gui"));
        assert_eq!(
            text,
            with_keys(
                &format!("\"{}\"", exec.display()),
                program.to_str().unwrap()
            ),
            "{name}"
        );
        // The script's PATH does not hold the directory, so only the full path finds it.
        let try_exec = text
            .lines()
            .find_map(|l| l.strip_prefix("TryExec="))
            .unwrap();
        let metadata = fs::metadata(try_exec).unwrap();
        assert!(metadata.is_file() && metadata.permissions().mode() & 0o111 != 0);
        validate(&home);
        home.run(&["uninstall"]);
        assert!(!home.path(DESKTOP).exists(), "{name}");
    }
}

/// Quotes, backslashes and `$` do not reach the entry through `install`, as the unit cannot
/// hold them, so the two functions of the script are run by themselves.
#[test]
fn desktop_values_are_escaped_as_the_specification_says() {
    let script = fs::read_to_string(root().join("dist/local.sh")).unwrap();
    let (_, from) = script.split_once("\ndesktop_string() {").unwrap();
    let (functions, _) = from.split_once("\n# Writes the desktop file").unwrap();
    let functions = format!("desktop_string() {{{functions}\n\"$1\" \"$2\"\n");
    let home = Home::new("escaping");
    for (path, exec, try_exec) in [
        ("/a/b-1.2/c", "/a/b-1.2/c", "/a/b-1.2/c"),
        ("/a b/c", r#""/a b/c""#, "/a b/c"),
        ("/50%/c", "/50%%/c", "/50%/c"),
        (r#"/a"b/c"#, r#""/a\\"b/c""#, r#"/a"b/c"#),
        (r"/a\b/c", r#""/a\\\\b/c""#, r"/a\\b/c"),
        ("/a$b/c", r#""/a\\$b/c""#, "/a$b/c"),
        ("/a`b/c", r#""/a\\`b/c""#, "/a`b/c"),
        ("/a'b;c/d", r#""/a'b;c/d""#, "/a'b;c/d"),
    ] {
        for (function, expected) in [("desktop_exec", exec), ("desktop_string", try_exec)] {
            let out = home
                .command("/bin/sh")
                .args(["-c", &functions, "local.sh", function, path])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected}\n"),
                "{function} {path}"
            );
        }
    }
}

#[test]
fn an_entry_of_the_earlier_script_is_replaced_and_both_forms_are_removed() {
    let old = shipped("desktop/crabrandr.desktop");
    let home = Home::new("menu update");
    home.run(&["install"]);
    let new = home.read(DESKTOP);

    // As an earlier install left it: the shipped entry, with its checksum in the record.
    let sum = home
        .command("/bin/sh")
        .args(["-c", "cksum <\"$1\"", "sh"])
        .arg(root().join("dist/desktop/crabrandr.desktop"))
        .output()
        .unwrap();
    let record = ".local/share/crabrandr-local/installed";
    let path = home.path(DESKTOP).display().to_string();
    let lines: String = home
        .read(record)
        .lines()
        .filter(|l| !l.ends_with(&path))
        .map(|l| format!("{l}\n"))
        .collect();
    let line = format!(
        "file\t{}\t{path}\n",
        String::from_utf8(sum.stdout).unwrap().trim_end()
    );
    home.write(record, &(lines + &line));
    home.write(DESKTOP, &old);
    home.run(&["install"]);
    assert_eq!(home.read(DESKTOP), new);

    home.write(DESKTOP, &old);
    home.run(&["uninstall"]);
    assert!(!home.path(DESKTOP).exists());

    // Neither needs the record: a copy made by hand, and one equal to the new entry.
    for text in [&old, &new] {
        home.write(DESKTOP, text);
        home.write(PROGRAM, "by hand\n");
        let output = home.run(&["uninstall"]);
        assert!(!home.path(DESKTOP).exists(), "{output}");
    }
    home.write(DESKTOP, &old);
    home.run(&["install"]);
    assert_eq!(home.read(DESKTOP), new);

    // Changed by the user, then equal to what would be written: not reported.
    home.write(DESKTOP, "mine\n");
    home.run(&["install"]);
    home.write(DESKTOP, &new);
    fs::remove_file(home.path(record)).unwrap();
    let text = home.run(&["install"]);
    assert!(!text.contains("kept "), "{text}");
}

#[test]
fn a_path_with_an_equals_sign_leaves_the_entry_as_shipped() {
    let mut home = Home::new("menu equals");
    home.extra = vec![("CARGO_HOME", home.path("a=b").display().to_string())];
    let text = home.run(&["install"]);
    let said = format!(
        "the entry this script writes runs crabrandr-gui by name and needs {} on the \
         launcher's PATH",
        home.path("a=b/bin").display()
    );
    assert!(text.contains(&said), "{text}");
    assert_eq!(home.read(DESKTOP), shipped("desktop/crabrandr.desktop"));

    // An entry the user changed stays: nothing is claimed about what it runs.
    home.write(DESKTOP, "mine\n");
    let text = home.run(&["install"]);
    assert!(
        text.contains("it differs from what was installed"),
        "{text}"
    );
    assert!(text.contains(&said), "{text}");
    assert!(!text.contains("the menu entry runs"), "{text}");
    assert_eq!(home.read(DESKTOP), "mine\n");
}

#[test]
fn install_says_what_dmenu_run_needs_only_when_the_programs_are_not_on_path() {
    let mut home = Home::new("on path");
    let bin = home.path(".cargo/bin").display().to_string();
    home.write(".profile", "mine\n");
    home.write(".bashrc", "mine\n");
    let text = home.run(&["install"]);
    for part in [
        format!("{bin} is not on PATH"),
        "dmenu_run and rofi -show run".to_owned(),
        "before i3 starts".to_owned(),
        "not only in the shell's rc file".to_owned(),
    ] {
        assert!(text.contains(&part), "{part}: {text}");
    }
    assert_eq!(home.read(".profile"), "mine\n");
    assert_eq!(home.read(".bashrc"), "mine\n");

    let tools = home.scratch.join("path").display().to_string();
    for entry in [bin.clone(), format!("{bin}/")] {
        home.extra = vec![("PATH", format!("{tools}:{entry}"))];
        let text = home.run(&["install"]);
        assert!(!text.contains("is not on PATH"), "{entry}: {text}");
    }
}

#[test]
fn a_program_found_through_a_link_to_the_installed_one_needs_no_advice() {
    let mut home = Home::new("linked on path");
    let links = home.path("links");
    fs::create_dir_all(&links).unwrap();
    symlink(home.path(GUI), links.join("crabrandr-gui")).unwrap();
    let tools = home.scratch.join("path");
    home.extra = vec![("PATH", format!("{}:{}", tools.display(), links.display()))];
    let text = home.run(&["install"]);
    assert!(!text.contains("dmenu_run"), "{text}");
}

#[test]
fn another_program_of_the_name_on_path_is_named() {
    let mut home = Home::new("other on path");
    home.write("package/crabrandr-gui", "of a package\n");
    let other = home.path("package/crabrandr-gui");
    fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
    let tools = home.scratch.join("path").display().to_string();
    let package = home.path("package").display().to_string();
    let bin = home.path(".cargo/bin").display().to_string();
    let said = format!(
        "dmenu_run and rofi -show run start {}, not {}.",
        other.display(),
        home.path(GUI).display()
    );

    // A dry run before anything is installed: off PATH the other one stays the one found, on
    // PATH the installed one may come first.
    home.extra = vec![("PATH", format!("{tools}:{package}"))];
    let text = home.run(&["install", "--dry-run"]);
    assert!(text.contains(&said), "{text}");
    home.extra = vec![("PATH", format!("{tools}:{bin}:{package}"))];
    let text = home.run(&["install", "--dry-run"]);
    assert!(!text.contains("dmenu_run"), "{text}");

    for (path, named) in [
        (format!("{tools}:{package}"), true),
        (format!("{tools}:{package}:{bin}"), true),
        (format!("{tools}:{bin}:{package}"), false),
    ] {
        home.extra = vec![("PATH", path.clone())];
        let text = home.run(&["install"]);
        assert_eq!(text.contains(&said), named, "{path}: {text}");
        assert!(!text.contains("do not list"), "{path}: {text}");
        assert!(!text.contains("add that directory"), "{path}: {text}");
    }
}

#[test]
fn a_directory_that_cannot_be_on_path_is_not_asked_to_be() {
    let mut home = Home::new("menu colon");
    home.extra = vec![("CARGO_HOME", home.path("a:b").display().to_string())];
    let text = home.run(&["install"]);
    assert!(text.contains("it cannot be put on PATH"), "{text}");
    assert!(!text.contains("add that directory"), "{text}");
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

/// A clone without one of the PNG files is noticed before anything is built or written.
#[test]
fn install_refuses_a_clone_without_an_icon() {
    let home = Home::new("no icon");
    let clone = home.scratch.join("clone");
    fs::create_dir_all(clone.join("dist")).unwrap();
    let icons = clone.join("crates/crabrandr-gui/icons");
    fs::create_dir_all(&icons).unwrap();
    fs::copy(root().join("dist/local.sh"), clone.join("dist/local.sh")).unwrap();
    for dir in ["man", "desktop", "systemd"] {
        symlink(root().join("dist").join(dir), clone.join("dist").join(dir)).unwrap();
    }
    for (source, _) in ICONS {
        if source != "24x24.png" {
            fs::copy(
                root().join("crates/crabrandr-gui/icons").join(source),
                icons.join(source),
            )
            .unwrap();
        }
    }
    let mut command = home.command("/bin/sh");
    command.arg(clone.join("dist/local.sh")).arg("install");
    home.check_isolation(&command);
    let out = command.output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(text.contains("24x24.png is missing"), "{text}");
    assert!(home.snapshot().is_empty());
    assert_eq!(home.log(), "");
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
fn uninstall_takes_the_programs_from_every_root_that_install_used() {
    let mut home = Home::new("two roots");
    for (key, root) in [("CARGO_HOME", "one"), ("CARGO_INSTALL_ROOT", "two words")] {
        home.extra = vec![(key, home.path(root).display().to_string())];
        home.run(&["install"]);
    }
    // Neither of the two is what the environment names now.
    home.extra.clear();
    home.run(&["uninstall"]);
    for root in ["one", "two words"] {
        for program in ["crabrandr", "crabrandr-gui"] {
            let path = home.path(&format!("{root}/bin/{program}"));
            assert!(!path.exists(), "{}", path.display());
        }
    }
    assert!(!home.path(".local/share/crabrandr-local").exists());
}

#[test]
fn a_root_cargo_could_not_empty_stays_recorded() {
    let mut home = Home::new("kept root");
    let other = home.path("other").display().to_string();
    home.extra = vec![("CARGO_INSTALL_ROOT", other), ("FAIL_CARGO", String::new())];
    home.run(&["install"]);
    home.extra[1].1 = "crabrandr".to_owned();
    home.run(&["uninstall"]);
    assert!(home.path("other/bin/crabrandr").exists());

    // Without the variable, only the record says where the program is.
    home.extra.clear();
    home.run(&["uninstall"]);
    assert!(!home.path("other/bin/crabrandr").exists());
    assert!(!home.path(".local").exists(), "{:?}", home.snapshot());
}

#[test]
fn the_advice_to_kill_the_daemon_spares_a_unit_of_a_package() {
    for active in [false, true] {
        let home = Home::new(&format!("socket {active}"));
        fs::write(home.scratch.join("run/crabrandr.sock"), "").unwrap();
        if active {
            home.set_state("active");
        }
        let text = home.run(&["uninstall"]);
        assert_eq!(text.contains("pkill"), !active, "{text}");
        assert_eq!(text.contains("was left running"), active, "{text}");
    }
}

#[test]
fn a_percent_sign_is_escaped_in_the_unit() {
    let mut home = Home::new("percent");
    home.extra = vec![("CARGO_HOME", home.path("50%h").display().to_string())];
    home.run(&["install"]);
    let exec = format!(
        "ExecStart=\"{}\" daemon",
        home.path("50%%h/bin/crabrandr").display()
    );
    assert!(home.read(UNIT).contains(&exec), "{}", home.read(UNIT));
}

#[test]
fn a_path_a_unit_cannot_hold_is_refused_before_anything_is_built() {
    for (n, bad) in ["a\"b", "a'b", "a\\b", "a$b", "a;b"].iter().enumerate() {
        let mut home = Home::new(&format!("quote {n}"));
        home.extra = vec![("CARGO_HOME", home.path(bad).display().to_string())];
        let (out, text) = home.run_with_input(&["install"], "");
        assert!(!out.status.success(), "{bad}: {text}");
        assert!(text.contains("into a systemd unit"), "{bad}: {text}");
        assert!(home.snapshot().is_empty(), "{bad}");
        assert!(!home.log().contains("cargo"), "{bad}");
    }
}

/// With `HOME` empty or unset the script is not run: only its lines up to the first one that
/// touches a file, which hold the check.
#[test]
fn an_empty_or_unset_home_is_refused() {
    let script = fs::read_to_string(root().join("dist/local.sh")).unwrap();
    let (guard, _) = script.split_once("\nsrc=").unwrap();
    for word in [
        "mktemp",
        "mkdir",
        "rm ",
        "cp ",
        "cargo install",
        "systemctl",
    ] {
        assert!(!guard.contains(word), "{word} before the check");
    }
    let guard = format!("{guard}\necho reached\n");
    let home = Home::new("no home");
    let scratch_home = home.scratch.join("home").display().to_string();
    for (value, accepted) in [
        (Some(""), false),
        (None, false),
        (Some(scratch_home.as_str()), true),
    ] {
        let mut command = home.command("/bin/sh");
        match value {
            Some(value) => command.env("HOME", value),
            None => command.env_remove("HOME"),
        };
        let out = command
            .args(["-c", &guard, "local.sh", "uninstall", "--purge"])
            .output()
            .unwrap();
        assert_eq!(out.status.success(), accepted, "{value:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.contains("reached"), accepted, "{value:?}");
    }
}

/// Unset and empty both mean the directory under `HOME`, never the root of the file system
/// or the working directory.
#[test]
fn empty_and_unset_directories_fall_back_to_those_under_home() {
    const KEYS: [&str; 6] = [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "CARGO_HOME",
        "CARGO_INSTALL_ROOT",
    ];
    for unset in [false, true] {
        let mut home = Home::new(&format!("fallback {unset}"));
        if unset {
            home.unset = KEYS.into();
        } else {
            home.extra = KEYS.map(|key| (key, String::new())).into();
        }
        user_files(&home);
        home.run(&["install"]);
        for file in [UNIT, DESKTOP, PAGE, PROGRAM] {
            assert!(home.path(file).exists(), "{unset} {file}");
        }
        let (out, text) = home.run_with_input(&["uninstall", "--purge"], "y\n");
        assert!(out.status.success(), "{text}");
        for file in [UNIT, PROGRAM, ".config/crabrandr", ".local/state/crabrandr"] {
            assert!(!home.path(file).exists(), "{unset} {file}");
        }
    }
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

/// Lines that run one of the programs: each must be named.
const MONITOR_LINES: [&str; 16] = [
    "exec_always --no-startup-id xrandr --output DP-1 --primary",
    "exec --no-startup-id autorandr --change",
    "  exec_always ~/.screenlayout/desk.sh",
    "exec sh \"$HOME/.screenlayout/my desk.sh\"",
    "exec_always \"sleep 1 && xrandr --output DP-1 --auto\"",
    "exec --no-startup-id /usr/bin/xrandr --dpi 96",
    "exec_always --no-startup-id sh -c 'sleep 2; autorandr -c'",
    "exec_always --no-startup-id \"bash -lc \\\"xrandr --auto\\\"\"",
    "Exec_Always XRANDR_X=1 nohup xrandr --auto &",
    "exec_always (sleep 2; xrandr --auto)",
    "exec_always $screens --primary",
    "exec_always $layout",
    "exec_always . ~/.screenlayout/desk.sh",
    "exec timeout 5s xrandr --auto",
    "exec picom; xrandr --auto",
    "\texec_always\txrandr",
];

/// Lines that do not: none may be named.
const OTHER_LINES: [&str; 14] = [
    "# exec_always xrandr --auto",
    "   \t# exec --no-startup-id autorandr -c",
    "exec --no-startup-id xrandr-applet",
    "exec --no-startup-id notify-send xrandr",
    "exec notify-send 'layout; xrandr was run'",
    "exec_always --no-startup-id feh --bg-fill ~/.screenlayout.png",
    "exec cat ~/.screenlayout/desk.sh",
    "exec picom # xrandr",
    "exec picom # ; xrandr",
    "bindsym $mod+x exec xrandr --auto",
    "set $screens xrandr --output DP-1",
    "set $layout ~/.screenlayout/desk.sh",
    "for_window [class=\"xrandr\"] floating enable",
    "exec_always --no-startup-id autorandr-launcher",
];

/// The heading above the named lines.
const NAMED: &str = "run xrandr, autorandr or a screen layout script:";

fn assert_named(text: &str, config: &Path, number: usize, line: &str) {
    let named = format!("    {}:{number}: {}\n", config.display(), line.trim_start());
    assert!(text.contains(&named), "{named:?} not in: {text}");
}

#[test]
fn install_names_the_i3_lines_that_set_up_monitors_and_changes_none() {
    for (name, config) in [("monitors", I3), ("monitors old", ".i3/config")] {
        let home = Home::new(name);
        let lines: Vec<&str> = OTHER_LINES.iter().chain(&MONITOR_LINES).copied().collect();
        // No final newline.
        home.write(config, &lines.join("\n"));
        let before = home.snapshot();
        let dry: [&[&str]; 2] = [&["install", "--dry-run"], &["install", "--i3", "--dry-run"]];
        for args in dry {
            let text = home.run(args);
            assert!(text.contains(NAMED), "{text}");
            assert_eq!(home.snapshot(), before);
        }
        for args in [&["install"][..], &["install", "--i3"]] {
            let text = home.run(args);
            assert!(text.contains("every reload"), "{text}");
            for (index, line) in MONITOR_LINES.iter().enumerate() {
                let number = OTHER_LINES.len() + index + 1;
                assert_named(&text, &home.path(config), number, line);
            }
            for number in 1..=OTHER_LINES.len() {
                let at = format!("{}:{number}:", home.path(config).display());
                assert!(!text.contains(&at), "{at} {text}");
            }
            assert!(!text.contains("Not checked"), "{text}");
            assert!(home.read(config).starts_with(&lines.join("\n")));
        }
    }
}

#[test]
fn lines_that_change_nothing_are_not_said_to_set_up_monitors() {
    let home = Home::new("monitor queries");
    let lines = [
        "exec xrandr --query | grep primary",
        "exec xrandr --listmonitors",
        "exec autorandr --list",
        "exec command -v xrandr",
        "exec xrandr --dpi 96",
    ];
    home.write(I3, &lines.join("\n"));
    let text = home.run(&["install"]);
    assert!(text.contains(NAMED), "{text}");
    for (index, line) in lines.iter().enumerate() {
        assert_named(&text, &home.path(I3), index + 1, line);
    }
    // What the lines do, and the advice to remove them, hold only for those that set up outputs.
    assert!(!text.contains("set up monitors"), "{text}");
    assert!(
        text.contains("Those that set up outputs then undo"),
        "{text}"
    );
    assert!(text.contains("remove or comment out those."), "{text}");
    assert!(!text.contains("remove them"), "{text}");
}

#[test]
fn a_config_without_such_a_line_gets_no_warning() {
    for (name, config) in [
        ("no config", None),
        ("empty config", Some(String::new())),
        ("harmless config", Some(OTHER_LINES.join("\n") + "\n")),
    ] {
        let home = Home::new(name);
        if let Some(config) = &config {
            home.write(I3, config);
        }
        for args in [&["install"][..], &["install", "--i3"], &["install", "--i3"]] {
            let text = home.run(args);
            assert!(!text.contains(NAMED), "{name}: {text}");
            assert!(!text.contains("ot check"), "{name}: {text}");
        }
    }
}

#[test]
fn continued_lines_links_and_includes_are_named_as_i3_reads_them() {
    let home = Home::new("monitor link");
    home.write(
        "dot files/i3",
        "# not continued \\\nexec_always xrandr --auto\r\n\
         exec_always --no-startup-id \\\n    autorandr -c\n\
         include config.d/*.conf\n  include $HOME/`hostname`.conf\n# include other\n",
    );
    fs::create_dir_all(home.path(".config/i3")).unwrap();
    symlink(home.path("dot files/i3"), home.path(I3)).unwrap();
    // An included file is not read, and a second config that i3 does not read is not either.
    home.write(".config/i3/config.d/a.conf", "exec xrandr --auto\n");
    home.write(".i3/config", "exec xrandr --auto\n");
    let text = home.run(&["install"]);
    let config = home.path(I3);
    assert_named(&text, &config, 2, "exec_always xrandr --auto");
    assert_named(
        &text,
        &config,
        3,
        "exec_always --no-startup-id     autorandr -c",
    );
    assert!(text.contains("Not checked"), "{text}");
    assert_named(&text, &config, 5, "include config.d/*.conf");
    assert_named(&text, &config, 6, "include $HOME/`hostname`.conf");
    for never in [":7:", "a.conf", ".i3/config"] {
        assert!(!text.contains(never), "{never}: {text}");
    }
}

#[test]
fn a_config_that_cannot_be_read_is_named_as_not_checked() {
    let home = Home::new("monitor unreadable");
    home.write(I3, "exec_always xrandr --auto\n");
    fs::set_permissions(home.path(I3), fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it whatever its mode, but the script refuses to run as root anyway.
    for args in [&["install"][..], &["install", "--i3"]] {
        let text = home.run(args);
        assert!(text.contains("did not check"), "{text}");
    }
    fs::set_permissions(home.path(I3), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(home.read(I3), "exec_always xrandr --auto\n");
}
