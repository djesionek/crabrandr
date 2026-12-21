use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use cosmic_text::{FontSystem, fontdb};
use crabrandr::protocol::{
    Call, HelloResult, PROTOCOL_VERSION, Request, Response, StatusResult, Target,
};
use crabrandr_core::{preset::Preset, store::ProfileStore};

use super::{
    dock::{Dock, Step},
    menu::{Rect, entries, monitor_of, note, place, step},
    render::{Renderer, icon, server_bytes},
    *,
};
use crate::{
    chooser::Item,
    session::tests::{Harness, TempDir, fake_daemon, harness},
};

fn choices(items: Vec<Item>) -> Result<Choices, String> {
    Ok(Choices {
        items,
        notices: Vec::new(),
        setup: Fingerprint::new("1".repeat(64)),
    })
}

fn profile(name: &str) -> Item {
    Item::Profile(name.to_owned())
}

fn labels(entries: &[menu::Entry]) -> Vec<&str> {
    entries.iter().map(|e| e.label.as_str()).collect()
}

#[test]
fn the_menu_has_the_entries_of_r_tray_1() {
    let listed = choices(vec![
        profile("work"),
        profile("desk"),
        Item::Preset(Preset::Mirror),
        Item::Editor,
    ]);
    let menu = entries(&listed, &Daemon::Running { paused: false }, false);
    assert_eq!(
        labels(&menu),
        [
            "Profile of this setup: work",
            "Mirror",
            "work",
            "desk",
            "Pause daemon",
            "Open editor"
        ]
    );
    let actions: Vec<_> = menu.iter().map(|e| e.action.clone()).collect();
    assert_eq!(
        actions,
        [
            None,
            Some(Action::Apply(Item::Preset(Preset::Mirror))),
            Some(Action::Apply(profile("work"))),
            Some(Action::Apply(profile("desk"))),
            Some(Action::SetPaused(true)),
            Some(Action::OpenEditor),
        ]
    );
    let separated: Vec<_> = menu.iter().map(|e| e.separated).collect();
    assert_eq!(separated, [false, true, true, false, true, false]);
}

#[test]
fn a_paused_daemon_is_resumed_and_without_one_nothing_is() {
    let listed = choices(vec![Item::Editor]);
    let entry = |daemon| {
        let menu = entries(&listed, &daemon, false);
        assert_eq!(menu[0].label, "No profile for this setup");
        menu[menu.len() - 2].clone()
    };
    let paused = entry(Daemon::Running { paused: true });
    assert_eq!(paused.label, "Resume daemon");
    assert_eq!(paused.action, Some(Action::SetPaused(false)));
    assert_eq!(entry(Daemon::Absent).action, None);
}

#[test]
fn nothing_is_applied_while_an_apply_runs() {
    let listed = choices(vec![profile("desk"), Item::Preset(Preset::Mirror)]);
    let menu = entries(&listed, &Daemon::Running { paused: false }, true);
    let applies = |e: &menu::Entry| matches!(e.action, Some(Action::Apply(_)));
    assert!(!menu.iter().any(applies), "{menu:?}");
    assert!(menu.iter().any(|e| e.action == Some(Action::OpenEditor)));
}

#[test]
fn a_list_that_cannot_be_read_is_explained_in_full() {
    let error = "cannot read profiles: ".to_owned() + &"x".repeat(150) + " and the end";
    let menu = entries(&Err(error.clone()), &Daemon::Absent, false);
    let rows = &menu[..menu.len() - 2];
    assert!(rows.iter().all(|e| e.label.chars().count() <= 56));
    let shown: String = labels(rows).concat();
    assert_eq!(shown.replace(' ', ""), error.replace(' ', ""));
    assert_eq!(menu.last().unwrap().action, Some(Action::OpenEditor));
    assert_eq!(note("").len(), 1);
}

#[test]
fn the_keyboard_skips_what_cannot_be_picked_and_goes_around() {
    let menu = entries(&choices(vec![profile("desk")]), &Daemon::Absent, false);
    // Header, profile, pause (no daemon), editor.
    assert_eq!(step(&menu, None, true), Some(1));
    assert_eq!(step(&menu, Some(1), true), Some(3));
    assert_eq!(step(&menu, Some(3), true), Some(1));
    assert_eq!(step(&menu, None, false), Some(3));
    assert_eq!(step(&menu, Some(3), false), Some(1));
    assert_eq!(step(&menu, Some(1), false), Some(3));
    assert_eq!(step(&[], None, true), None);
    assert_eq!(step(&note("x"), None, false), None);
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn the_menu_stays_on_the_monitor_of_the_icon() {
    let right = rect(1920, 0, 1280, 720);
    let monitors = [rect(0, 0, 1920, 1080), right];
    // A bar at the bottom, the tray at its right end.
    let icon = rect(3180, 700, 20, 20);
    assert_eq!(monitor_of(icon, &monitors), Some(right));
    let (x, y) = place(icon, 300, 200, right);
    assert_eq!((x, y), (2900, 500));
    // A bar at the top, the icon at the left end of the second monitor.
    let icon = rect(1920, 0, 20, 20);
    assert_eq!(place(icon, 300, 200, right), (1920, 20));
    // A menu that would cross the edge on either side, and one larger than the monitor.
    assert_eq!(place(rect(2100, 300, 20, 20), 1200, 500, right), (1920, 0));
    assert_eq!(place(icon, 2000, 900, right), (1920, 0));
    assert_eq!(
        monitor_of(rect(9000, 0, 1, 1), &monitors),
        Some(monitors[0])
    );
    assert_eq!(monitor_of(icon, &[]), None);
}

#[test]
fn the_icon_docks_with_the_owner_or_waits_for_an_announcement() {
    let now = Instant::now();
    let mut dock = Dock::default();
    assert_eq!(dock.start(None), []);
    assert_eq!(dock.announced(7), [Step::Dock(7)]);
    dock.embedded();
    // Announced again while the icon is there: nothing to do.
    assert_eq!(dock.announced(7), []);
    // Another manager takes over.
    assert_eq!(dock.announced(8), [Step::Drop, Step::Dock(8)]);
    // Gone without a successor; then one appears.
    assert_eq!(dock.lost(None, now), [Step::Drop]);
    assert_eq!(dock.manager(), None);
    assert_eq!(dock.lost(None, now), []);
    assert_eq!(dock.announced(9), [Step::Dock(9)]);

    assert_eq!(Dock::default().start(Some(3)), [Step::Dock(3)]);
}

#[test]
fn a_manager_that_never_took_the_icon_is_asked_again() {
    let mut dock = Dock::default();
    dock.start(Some(7));
    assert_eq!(dock.announced(7), [Step::Drop, Step::Dock(7)]);
}

#[test]
fn a_manager_that_keeps_handing_the_icon_back_is_not_asked_without_end() {
    let now = Instant::now();
    let mut dock = Dock::default();
    dock.start(Some(7));
    for _ in 0..5 {
        assert_eq!(dock.lost(Some(7), now), [Step::Drop, Step::Dock(7)]);
    }
    assert_eq!(dock.lost(Some(7), now), [Step::Drop]);
    // Its next announcement starts over, and so does time.
    assert_eq!(dock.announced(7), [Step::Dock(7)]);
    assert_eq!(dock.lost(Some(7), now), [Step::Drop, Step::Dock(7)]);
    let later = now + Duration::from_secs(11);
    for _ in 0..4 {
        dock.lost(Some(7), now);
    }
    assert_eq!(dock.lost(Some(7), later), [Step::Drop, Step::Dock(7)]);
}

/// A renderer with the font iced bundles, so that none of the system's is needed.
fn renderer(dpi: f32) -> Renderer {
    let mut db = fontdb::Database::new();
    db.load_font_data(iced_graphics::text::FIRA_SANS_REGULAR.to_vec());
    db.set_sans_serif_family("Fira Sans");
    let fonts = FontSystem::new_with_locale_and_db("en-US".to_owned(), db);
    Renderer::with_fonts(fonts, dpi).unwrap()
}

#[test]
fn without_a_font_there_is_no_renderer() {
    let fonts = FontSystem::new_with_locale_and_db("en-US".to_owned(), fontdb::Database::new());
    assert!(Renderer::with_fonts(fonts, 96.0).is_none());
}

#[test]
fn the_menu_is_drawn_with_its_rows_text_and_selection() {
    let mut renderer = renderer(96.0);
    let menu = entries(&choices(vec![profile("desk")]), &Daemon::Absent, false);
    let layout = renderer.layout(&menu);
    assert_eq!(layout.rows.len(), menu.len());
    for (row, &(top, bottom)) in layout.rows.iter().enumerate() {
        assert_eq!(layout.row_at(top as i32), Some(row));
        assert_eq!(layout.row_at(bottom as i32 - 1), Some(row));
    }
    assert_eq!(layout.row_at(-1), None);
    assert_eq!(layout.row_at(layout.height as i32), None);

    let plain = renderer.menu(&menu, &layout, None).unwrap();
    let pixel = |pixmap: &tiny_skia::Pixmap, x, y| {
        let p = pixmap.pixel(x, y).unwrap();
        (p.red(), p.green(), p.blue())
    };
    // Text puts light pixels into the row of the profile.
    let (top, bottom) = layout.rows[1];
    let light = (top..bottom)
        .flat_map(|y| (2..layout.width - 2).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(&plain, x, y).0 > 0x90)
        .count();
    assert!(light > 10, "{light}");

    let selected = renderer.menu(&menu, &layout, Some(1)).unwrap();
    assert_ne!(pixel(&selected, 2, top + 2), pixel(&plain, 2, top + 2));
    // A row that cannot be picked is not highlighted.
    let header = renderer.menu(&menu, &layout, Some(0)).unwrap();
    assert_eq!(header.data(), plain.data());
}

#[test]
fn the_menu_grows_with_the_dpi_and_a_long_name_is_cut_off() {
    let menu = entries(
        &choices(vec![profile(&"m".repeat(200))]),
        &Daemon::Absent,
        false,
    );
    let (small, large) = (renderer(96.0).layout(&menu), renderer(192.0).layout(&menu));
    assert_eq!(small.width, 420 + 24);
    assert_eq!(large.width, 2 * small.width);
    assert_eq!(large.rows[0].1 - large.rows[0].0, 48);
    let mut renderer = renderer(96.0);
    let pixmap = renderer.menu(&menu, &small, None).unwrap();
    // The right margin stays clear of the name.
    let (top, bottom) = small.rows[1];
    let margin = small.width - 11..small.width - 2;
    assert!((top..bottom).all(|y| {
        margin
            .clone()
            .all(|x| pixmap.pixel(x, y).unwrap().red() == 0x22)
    }));
}

#[test]
fn the_icon_is_drawn_at_any_size_as_the_server_takes_it() {
    for (width, height) in [(16, 16), (40, 22), (1, 1)] {
        let pixmap = icon(width, height).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (width, height));
    }
    let pixmap = icon(22, 22).unwrap();
    assert!(pixmap.pixels().iter().any(|p| p.red() > 0x90));
    assert!(icon(0, 1).is_none());

    let pixel = tiny_skia::PremultipliedColorU8::from_rgba(1, 2, 3, 255).unwrap();
    assert_eq!(server_bytes(&[pixel], false), [3, 2, 1, 0]);
    assert_eq!(server_bytes(&[pixel], true), [0, 1, 2, 3]);
}

/// A daemon that answers `hello` and `status`, and everything else with `{}`.
fn status_daemon(socket: &Path, paused: bool) -> Arc<Mutex<Vec<Call>>> {
    let listener = UnixListener::bind(socket).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let request: Request = serde_json::from_str(&line.unwrap()).unwrap();
                let response = match &request.call {
                    Call::Hello(_) => Response::ok(
                        request.id,
                        &HelloResult {
                            version: PROTOCOL_VERSION,
                            daemon: "test".to_owned(),
                            apply_bound_ms: None,
                        },
                    ),
                    Call::Status(_) => Response::ok(
                        request.id,
                        &StatusResult {
                            setup: None,
                            paused,
                            paused_since: None,
                            trial: false,
                            revert_pending: false,
                            revert_failed: None,
                            revert_asked: false,
                        },
                    ),
                    _ => Response::ok(request.id, &serde_json::json!({})),
                };
                seen.lock().unwrap().push(request.call);
                let mut line = serde_json::to_vec(&response).unwrap();
                line.push(b'\n');
                stream.write_all(&line).unwrap();
            }
        }
    });
    calls
}

fn socket(h: &Harness) -> &Path {
    h.session.socket.as_deref().unwrap()
}

fn mirror() -> Action {
    Action::Apply(Item::Preset(Preset::ExtendRight))
}

#[test]
fn the_list_says_whether_a_daemon_runs_and_is_paused() {
    let h = harness();
    assert_eq!(Listing::read(&h.session).daemon, Daemon::Absent);
    status_daemon(socket(&h), true);
    let listing = Listing::read(&h.session);
    assert_eq!(listing.daemon, Daemon::Running { paused: true });
    assert!(listing.setup().is_some());
}

#[test]
fn pause_and_resume_are_asked_of_the_daemon() {
    let h = harness();
    let error = perform(&h.session, &Action::SetPaused(true), None).unwrap_err();
    assert_eq!(error, "no daemon is running");

    let calls = status_daemon(socket(&h), false);
    perform(&h.session, &Action::SetPaused(true), None).unwrap();
    assert!(matches!(calls.lock().unwrap().last(), Some(Call::Pause(_))));
    perform(&h.session, &Action::SetPaused(false), None).unwrap();
    assert!(matches!(
        calls.lock().unwrap().last(),
        Some(Call::Resume(_))
    ));
}

#[test]
fn an_entry_applies_and_saves_as_the_chooser_does() {
    let h = harness();
    let setup = Listing::read(&h.session).setup();
    perform(&h.session, &mirror(), setup.as_ref()).unwrap();
    assert_eq!(h.display.applied().len(), 1);
    let profiles = ProfileStore::new(&h.session.store_root);
    assert_eq!(profiles.profiles().list().unwrap().items.len(), 1);
}

#[test]
fn with_a_daemon_the_entry_is_applied_by_it() {
    let h = harness();
    let setup = Listing::read(&h.session).setup();
    let calls = fake_daemon(socket(&h), None);
    perform(&h.session, &mirror(), setup.as_ref()).unwrap();
    assert!(
        matches!(
            calls.lock().unwrap().last(),
            Some(Call::Apply(p)) if p.save && matches!(p.target, Target::Layout { .. })
        ),
        "{calls:?}"
    );
    assert!(h.display.applied().is_empty());
}

#[test]
fn a_menu_of_another_setup_applies_nothing() {
    let h = harness();
    let other = Fingerprint::new("0".repeat(64));
    let error = perform(&h.session, &mirror(), Some(&other)).unwrap_err();
    assert!(error.contains("nothing was applied"), "{error}");
    assert!(perform(&h.session, &mirror(), None).is_err());
    assert!(h.display.applied().is_empty());
}

/// Stands in for `crabrandr-gui`: notes its arguments and stays until the file `quit`.
fn fake_gui(dir: &Path) -> PathBuf {
    let script = dir.join("gui.sh");
    let log = dir.join("started");
    let quit = dir.join("quit");
    std::fs::write(
        &script,
        format!(
            // It ends with its directory too, so that a failed test leaves none behind.
            "echo \"ran:$*\" >> '{}'\nwhile [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.01; done\n",
            log.display(),
            dir.display(),
            quit.display()
        ),
    )
    .unwrap();
    script
}

fn started(dir: &Path, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let log = std::fs::read_to_string(dir.join("started")).unwrap_or_default();
        let lines: Vec<String> = log.lines().map(str::to_owned).collect();
        if lines.len() >= count {
            // Long enough for one too many to show.
            std::thread::sleep(Duration::from_millis(100));
            return std::fs::read_to_string(dir.join("started"))
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
        }
        assert!(Instant::now() < deadline, "not started: {lines:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn one_editor_and_one_chooser_at_a_time() {
    let dir = TempDir::new();
    let script = fake_gui(dir.path());
    // `sh script args…`, as through a wrapper.
    let mut programs = Programs::new(script, vec!["sh".into()]);
    for _ in 0..3 {
        programs.open(Program::Editor).unwrap();
        programs.open(Program::Chooser).unwrap();
    }
    let mut lines = started(dir.path(), 2);
    lines.sort();
    assert_eq!(lines, ["ran:", "ran:chooser"]);

    // Closed ones are started anew.
    std::fs::write(dir.path().join("quit"), "").unwrap();
    programs.editor.as_mut().unwrap().wait().unwrap();
    programs.open(Program::Editor).unwrap();
    assert_eq!(started(dir.path(), 3).len(), 3);
    programs.editor.as_mut().unwrap().wait().unwrap();
    // The chooser may have been reaped by the start of the editor.
    if let Some(chooser) = programs.chooser.as_mut() {
        chooser.wait().unwrap();
    }
}

/// Whether the process `pid` is a zombie, `None` once nothing of it is left.
fn zombie(pid: u32) -> Option<bool> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
    Some(state == 'Z')
}

#[test]
fn a_program_that_ended_is_reaped_by_the_next_start_of_either() {
    let dir = TempDir::new();
    let script = fake_gui(dir.path());
    let mut programs = Programs::new(script, vec!["sh".into()]);
    programs.open(Program::Editor).unwrap();
    started(dir.path(), 1);
    let pid = programs.editor.as_ref().unwrap().id();
    std::fs::write(dir.path().join("quit"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while zombie(pid) != Some(true) {
        assert!(Instant::now() < deadline, "the editor did not end");
        std::thread::sleep(Duration::from_millis(10));
    }

    programs.open(Program::Chooser).unwrap();

    assert_eq!(zombie(pid), None, "left as a zombie");
    assert!(programs.editor.is_none());
    if let Some(chooser) = programs.chooser.as_mut() {
        chooser.wait().unwrap();
    }
}

#[test]
fn a_long_list_of_profiles_is_cut_and_says_by_how_much() {
    let names: Vec<String> = (0..20).map(|n| format!("p{n:02}")).collect();
    let items = names.iter().map(|name| profile(name)).collect();
    let menu = entries(&choices(items), &Daemon::Running { paused: false }, false);
    let shown: Vec<&str> = labels(&menu)
        .into_iter()
        .filter(|label| label.starts_with('p'))
        .collect();
    assert_eq!(shown.len(), 12, "{shown:?}");
    let more = menu.iter().find(|e| e.label.contains("8 more")).unwrap();
    assert_eq!(more.action, None);
    // Pause and the editor are still there, last.
    assert_eq!(menu.last().unwrap().action, Some(Action::OpenEditor));
    // A list that fits has no such row.
    let few = entries(&choices(vec![profile("a")]), &Daemon::Absent, false);
    assert!(!few.iter().any(|e| e.label.contains("more")));
}

#[test]
fn a_program_that_cannot_be_started_is_said() {
    let dir = TempDir::new();
    let mut programs = Programs::new(dir.path().join("missing"), Vec::new());
    let error = programs.open(Program::Editor).unwrap_err();
    assert!(error.starts_with("cannot start the editor"), "{error}");
}

#[test]
fn tray_false_never_reaches_the_display() {
    let dir = TempDir::new();
    let session = |config: &str| {
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Session::load(
            Some(dir.path().to_owned()),
            Some(dir.path().join("state")),
            None,
        )
    };
    let served = |config| {
        let mut served = false;
        run_with(session(config), |_, _| {
            served = true;
            Ok(())
        })
        .unwrap();
        served
    };
    assert!(!served("tray = false"));
    assert!(served("tray = true"));
    assert!(served(""));
    assert!(run_with(session("tray = "), |_, _| unreachable!()).is_err());
}
