//! Checks the packaging files (M6-05). `package()` of the PKGBUILD is run by bash on stand-in
//! binaries in a scratch directory, so neither makepkg nor a build or an install is needed.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const WORKFLOW: &str = include_str!("../../../.github/workflows/release.yml");

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A directory of this run's own, removed when the test ends, failed or not. A second test
/// run in the same target directory must not find its files here, nor remove these.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("packaging-{name}-{}", std::process::id()));
        // A killed run that had the same process id may have left files behind.
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn files(dir: &Path, base: &Path, into: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, base, into);
        } else {
            let relative = path.strip_prefix(base).unwrap();
            into.insert(relative.to_str().unwrap().to_owned());
        }
    }
}

#[test]
fn the_pkgbuild_installs_binaries_unit_desktop_entry_icons_and_man_pages() {
    let dir = Scratch::new("pkgbuild");
    let (src, pkg) = (dir.0.join("src"), dir.0.join("pkg"));
    let tree = src.join(format!("crabrandr-{}", env!("CARGO_PKG_VERSION")));
    fs::create_dir_all(tree.join("target/release")).unwrap();
    for shared in [
        "crates",
        "dist",
        "docs",
        "README.md",
        "LICENSE-MIT",
        "LICENSE-APACHE",
    ] {
        symlink(
            root().join(shared).canonicalize().unwrap(),
            tree.join(shared),
        )
        .unwrap();
    }
    for binary in ["crabrandr", "crabrandr-gui"] {
        fs::write(tree.join("target/release").join(binary), binary).unwrap();
    }

    let out = Command::new("bash")
        .args(["-euc", r#". "$1"; cd "$srcdir"; package"#, "bash"])
        .arg(root().join("dist/aur/PKGBUILD"))
        .env("srcdir", &src)
        .env("pkgdir", &pkg)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    let mut installed = BTreeSet::new();
    files(&pkg, &pkg, &mut installed);
    let mut wanted: BTreeSet<String> = [
        "usr/bin/crabrandr",
        "usr/bin/crabrandr-gui",
        "usr/lib/systemd/user/crabrandr.service",
        "usr/share/applications/crabrandr.desktop",
        "usr/share/icons/hicolor/scalable/apps/crabrandr.svg",
        "usr/share/icons/hicolor/16x16/apps/crabrandr.png",
        "usr/share/icons/hicolor/24x24/apps/crabrandr.png",
        "usr/share/icons/hicolor/32x32/apps/crabrandr.png",
        "usr/share/doc/crabrandr/README.md",
        "usr/share/doc/crabrandr/CLI.md",
        "usr/share/licenses/crabrandr/LICENSE-MIT",
        "usr/share/licenses/crabrandr/LICENSE-APACHE",
    ]
    .map(str::to_owned)
    .into();
    for page in fs::read_dir(root().join("dist/man")).unwrap() {
        let name = page.unwrap().file_name().into_string().unwrap();
        wanted.insert(format!("usr/share/man/man1/{name}"));
    }
    assert_eq!(installed, wanted);
    for binary in ["usr/bin/crabrandr", "usr/bin/crabrandr-gui"] {
        let mode = fs::metadata(pkg.join(binary)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{binary}");
    }

    // The unit and the desktop entry start what the package installed.
    let unit = fs::read_to_string(pkg.join("usr/lib/systemd/user/crabrandr.service")).unwrap();
    assert!(
        unit.lines()
            .any(|l| l == "ExecStart=/usr/bin/crabrandr daemon")
    );
    let entry = fs::read_to_string(pkg.join("usr/share/applications/crabrandr.desktop")).unwrap();
    for line in [
        "[Desktop Entry]",
        "Type=Application",
        "Exec=crabrandr-gui",
        "Icon=crabrandr",
    ] {
        assert!(entry.lines().any(|l| l == line), "{line}");
    }
    for (source, installed) in [
        ("logo.svg", "scalable/apps/crabrandr.svg"),
        ("16x16.png", "16x16/apps/crabrandr.png"),
        ("24x24.png", "24x24/apps/crabrandr.png"),
        ("32x32.png", "32x32/apps/crabrandr.png"),
    ] {
        assert_eq!(
            fs::read(pkg.join("usr/share/icons/hicolor").join(installed)).unwrap(),
            fs::read(root().join("crates/crabrandr-gui/icons").join(source)).unwrap(),
            "{installed}"
        );
    }
}

/// The PNG files are there and have the size their name says.
#[test]
fn the_png_icons_have_the_sizes_of_their_names() {
    for size in [16u32, 24, 32] {
        let file = format!("crates/crabrandr-gui/icons/{size}x{size}.png");
        let png = fs::read(root().join(&file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "{file}");
        let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        assert_eq!((side(16), side(20)), (size, size), "{file}");
    }
}

#[test]
fn the_pkgbuild_has_the_workspace_version() {
    let pkgbuild = fs::read_to_string(root().join("dist/aur/PKGBUILD")).unwrap();
    let line = format!("pkgver={}", env!("CARGO_PKG_VERSION"));
    assert!(pkgbuild.lines().any(|l| l == line), "{line}");
}

/// Runs the script in a tree with these two versions.
fn check_version(name: &str, version: &str, pkgver: &str, tag: &str) -> Output {
    let scratch = Scratch::new(name);
    let dir = &scratch.0;
    fs::create_dir_all(dir.join("dist/release")).unwrap();
    fs::create_dir_all(dir.join("dist/aur")).unwrap();
    let script = dir.join("dist/release/check-version.sh");
    fs::copy(root().join("dist/release/check-version.sh"), &script).unwrap();
    let manifest =
        format!("[workspace.package]\nversion = \"{version}\"\n\n[workspace.dependencies]\n");
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    fs::write(dir.join("dist/aur/PKGBUILD"), format!("pkgver={pkgver}\n")).unwrap();
    Command::new("bash").arg(script).arg(tag).output().unwrap()
}

#[test]
fn only_a_tag_of_the_release_version_passes() {
    let ok = check_version("tag-ok", "1.2.3", "1.2.3", "v1.2.3");
    assert!(ok.status.success(), "{ok:?}");
    for (name, version, pkgver, tag, reason) in [
        ("tag-other", "1.2.3", "1.2.3", "v1.2.4", "does not match"),
        ("tag-zero", "0.0.0", "0.0.0", "v0.0.0", "not a release"),
        ("tag-pkgver", "1.2.3", "1.2.2", "v1.2.3", "PKGBUILD"),
    ] {
        let out = check_version(name, version, pkgver, tag);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}");
        assert!(stderr.contains(reason), "{name}: {stderr}");
    }
}

/// The lines of one job of the workflow.
fn job(name: &str) -> Vec<&'static str> {
    let lines: Vec<&str> = WORKFLOW
        .lines()
        .skip_while(|l| *l != format!("  {name}:"))
        .skip(1)
        .take_while(|l| l.is_empty() || l.starts_with("    "))
        .map(str::trim)
        .collect();
    assert!(!lines.is_empty(), "no job {name}");
    lines
}

#[test]
fn a_tag_publishes_only_after_the_owner_turned_publishing_on() {
    assert!(WORKFLOW.contains("tags: [\"v*\"]"));
    let publish = job("publish");
    assert!(publish.contains(&"if: ${{ vars.CRATES_IO_PUBLISH == 'true' }}"));
    assert!(publish.contains(&"needs: verify"));
    assert!(publish.contains(&"run: cargo publish --locked --workspace"));
    let verify = job("verify");
    assert!(verify.contains(&"run: dist/release/check-version.sh \"$GITHUB_REF_NAME\""));
    assert!(verify.contains(&"run: cargo publish --locked --workspace --dry-run"));
    // The token is given to the publishing job alone.
    assert_eq!(WORKFLOW.matches("secrets.").count(), 1);
    assert!(
        publish
            .iter()
            .any(|l| l.contains("secrets.CARGO_REGISTRY_TOKEN"))
    );
}

#[test]
fn the_changelog_has_a_section_for_the_workspace_version() {
    let changelog = fs::read_to_string(root().join("CHANGELOG.md")).unwrap();
    let heading = format!("## [{}] - ", env!("CARGO_PKG_VERSION"));
    assert!(
        changelog.lines().any(|l| l.starts_with(&heading)),
        "{heading}"
    );
    // The section says what is not known to work yet, under its "Known open" part.
    let at = changelog.find("### Known open").expect("### Known open");
    let changelog = &changelog[at..];
    for open in [
        "Q8",
        "Hardware acceptance",
        "#25",
        "#40",
        "#52",
        "#57",
        "#63",
        "#66",
    ] {
        // Whole numbers only: "#25" is not named by "#252".
        let named = changelog.match_indices(open).any(|(at, _)| {
            let after = &changelog[at + open.len()..];
            !after.starts_with(|c: char| c.is_ascii_digit())
        });
        assert!(named, "{open}");
    }
}

/// The first paragraph of the changelog's release section says what README's status says.
#[test]
fn the_changelog_introduction_says_what_runs_in_ci_and_what_is_open() {
    let changelog = fs::read_to_string(root().join("CHANGELOG.md")).unwrap();
    let release = &changelog[changelog.find("\n## [").expect("a release section")..];
    let intro = release[..release.find("### ").expect("a part")]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(intro.contains("run in CI."), "{intro}");
    assert!(!intro.contains("repository is public"), "{intro}");
    assert!(intro.contains("#66"), "{intro}");
}

/// `pause` and `resume` fail without a daemon, and the daemon needs the state directory:
/// the general statements at the top of `docs/CLI.md` say so.
#[test]
fn the_command_line_reference_names_its_exceptions_at_the_top() {
    let cli = fs::read_to_string(root().join("docs/CLI.md")).unwrap();
    let top = cli[..cli.find("**Exit codes.**").expect("exit codes")]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        top.contains("Commands work without a daemon, except `pause` and `resume`"),
        "{top}"
    );
    assert!(
        top.contains("Only `apply`, `preset`, `save` and `daemon` need the state directory"),
        "{top}"
    );
}

#[test]
fn hardware_is_decided_before_publishing_can_be_switched_on() {
    let text = fs::read_to_string(root().join("dist/RELEASING.md")).unwrap();
    let hardware = text.find("hardware acceptance").expect("hardware bullet");
    let switch = text
        .find("`CRATES_IO_PUBLISH` to `true`")
        .expect("switch bullet");
    assert!(hardware < switch);
}

#[test]
fn every_step_of_the_release_checklist_says_who_does_it() {
    let text = fs::read_to_string(root().join("dist/RELEASING.md")).unwrap();
    let steps: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    assert!(steps.len() >= 8, "{steps:?}");
    for step in steps {
        assert!(
            step.contains("**agent-done**") || step.contains("**owner**"),
            "{step}"
        );
    }
    let bullets = text.lines().filter(|l| l.starts_with("- "));
    for bullet in bullets {
        assert!(bullet.contains("**owner**"), "{bullet}");
    }
}
