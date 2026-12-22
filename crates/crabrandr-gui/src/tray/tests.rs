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
    Started,
    dock::{Dock, Step},
    icon::{SIZES, drawing, icon, size_for},
    menu::{Rect, entries, monitor_of, note, place, step},
    render::{Layout, Renderer, argb_bytes, over_background, server_bytes},
    *,
};
use crate::{
    chooser::Item,
    session::tests::{Harness, TempDir, fake_daemon, harness},
};

fn choices(items: Vec<Item>) -> Result<Choices, String> {
    Ok(Choices {
        drawings: Vec::new(),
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
            "Preferred profile: work",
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

const GREY: [u8; 3] = [0xe8, 0xe8, 0xe8];

fn alpha_at(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> u8 {
    pixmap.pixel(x, y).unwrap().alpha()
}

#[test]
fn the_drawing_is_chosen_by_the_room_the_bar_gives() {
    assert_eq!(SIZES, [16, 22, 24, 32]);
    for (room, size) in [
        (0, 16),
        (15, 16),
        (16, 16),
        (21, 16),
        (22, 22),
        (23, 22),
        (24, 24),
        (31, 24),
        (32, 32),
        (200, 32),
    ] {
        assert_eq!(size_for(room), size, "{room}");
    }
}

#[test]
fn every_drawing_is_the_left_half_of_a_rectangular_grid_and_the_icon_mirrors_it() {
    for size in SIZES {
        let rows = drawing(size);
        assert!(rows.len() as u32 <= size, "{size}");
        for row in rows {
            assert_eq!(row.len() as u32, size / 2, "{size}: {row}");
            assert!(row.bytes().all(|b| b"#o,.".contains(&b)), "{size}: {row}");
        }
        let pixmap = icon(size, size, GREY).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (size, size));
        for y in 0..size {
            for x in 0..size / 2 {
                let (left, right) = (pixmap.pixel(x, y), pixmap.pixel(size - 1 - x, y));
                assert_eq!(left, right, "{size}: ({x}, {y})");
            }
        }
        // The two screens do not touch: a gap of clear columns lies in the middle.
        let middle = |x: u32| (0..size).all(|y| alpha_at(&pixmap, x, y) == 0);
        assert!(middle(size / 2 - 1) && middle(size / 2), "{size}");
    }
}

#[test]
fn every_icon_sits_in_the_middle_with_a_transparent_background() {
    for size in SIZES {
        let pixmap = icon(size, size, GREY).unwrap();
        for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size - 1, size - 1)] {
            assert_eq!(
                pixmap.pixel(x, y).unwrap(),
                tiny_skia::PremultipliedColorU8::TRANSPARENT
            );
        }
        let rows: Vec<u32> = (0..size)
            .filter(|&y| (0..size).any(|x| alpha_at(&pixmap, x, y) > 0))
            .collect();
        // Not further from the top than from the bottom by more than a pixel.
        let (first, last) = (rows[0], *rows.last().unwrap());
        assert!(
            first.abs_diff(size - 1 - last) <= 1,
            "{size}: {first} {last}"
        );
        // Solid strokes in the colour itself, and no other colour anywhere.
        let solid: Vec<_> = pixmap
            .pixels()
            .iter()
            .filter(|p| p.alpha() == 255)
            .collect();
        assert!(!solid.is_empty(), "{size}");
        assert!(solid.iter().all(|p| [p.red(), p.green(), p.blue()] == GREY));
        assert!(
            pixmap
                .pixels()
                .iter()
                .any(|p| p.alpha() > 100 && p.alpha() < 255),
            "softened corners, besides the glass"
        );
    }
}

#[test]
fn the_icon_takes_the_configured_colour_and_stays_in_the_middle_of_a_wider_window() {
    let pixmap = icon(40, 22, [0xff, 0x00, 0x80]).unwrap();
    let solid = pixmap.pixels().iter().find(|p| p.alpha() == 255).unwrap();
    assert_eq!((solid.red(), solid.green(), solid.blue()), (0xff, 0, 0x80));
    // Premultiplied: a translucent pixel holds the colour scaled by its alpha.
    let faint = pixmap.pixels().iter().find(|p| p.alpha() == 56).unwrap();
    assert_eq!(faint.red(), 56);
    assert_eq!(faint.green(), 0);
    // The drawing for 22 is 22 wide, in the middle of 40.
    assert!((0..9).all(|x| (0..22).all(|y| alpha_at(&pixmap, x, y) == 0)));
    assert!((31..40).all(|x| (0..22).all(|y| alpha_at(&pixmap, x, y) == 0)));
    assert!((9..31).any(|x| (0..22).any(|y| alpha_at(&pixmap, x, y) > 0)));
}

#[test]
fn the_icon_is_drawn_at_any_window_size() {
    for (width, height) in [(16, 16), (40, 22), (1, 1), (10, 30), (64, 64)] {
        let pixmap = icon(width, height, GREY).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (width, height));
    }
    assert!(icon(0, 1, GREY).is_none());
}

#[test]
fn pixels_go_to_the_server_with_or_without_alpha() {
    let pixel = tiny_skia::PremultipliedColorU8::from_rgba(1, 2, 3, 255).unwrap();
    assert_eq!(server_bytes(&[pixel], false), [3, 2, 1, 0]);
    assert_eq!(server_bytes(&[pixel], true), [0, 1, 2, 3]);
    let half = tiny_skia::PremultipliedColorU8::from_rgba(1, 2, 3, 128).unwrap();
    assert_eq!(argb_bytes(&[half], false), [3, 2, 1, 128]);
    assert_eq!(argb_bytes(&[half], true), [128, 1, 2, 3]);
}

#[test]
fn without_a_compositor_the_icon_is_blended_with_the_bar_behind_it() {
    let clear = tiny_skia::PremultipliedColorU8::TRANSPARENT;
    let solid = tiny_skia::PremultipliedColorU8::from_rgba(200, 100, 50, 255).unwrap();
    let half = tiny_skia::PremultipliedColorU8::from_rgba(100, 50, 25, 128).unwrap();
    // A bar of 0x204060, as the server sends it little endian.
    let bar = [0x60, 0x40, 0x20, 0x00].repeat(3);
    let flat = over_background(&[clear, solid, half], &bar, false);
    assert_eq!(
        flat[0],
        tiny_skia::PremultipliedColorU8::from_rgba(0x20, 0x40, 0x60, 255).unwrap()
    );
    assert_eq!(flat[1], solid);
    // 100 + 0x20 * 127 / 255 = 115, 50 + 0x40 * 127 / 255 = 81, 25 + 0x60 * 127 / 255 = 72.
    let mixed = tiny_skia::PremultipliedColorU8::from_rgba(115, 81, 72, 255).unwrap();
    assert_eq!(flat[2], mixed);
    // Big endian, and no background to go by: over black.
    let msb = over_background(&[clear], &[0, 0x20, 0x40, 0x60], true);
    assert_eq!(msb[0], flat[0]);
    let black = over_background(&[half], &[], false);
    assert_eq!(
        black[0],
        tiny_skia::PremultipliedColorU8::from_rgba(100, 50, 25, 255).unwrap()
    );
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
    ended(&programs.editor);
    programs.open(Program::Editor).unwrap();
    assert_eq!(started(dir.path(), 3).len(), 3);
    ended(&programs.editor);
    ended(&programs.chooser);
}

/// Waits until a started program has ended and been reaped.
fn ended(program: &Option<Started>) {
    let program = program.as_ref().expect("nothing was started");
    let deadline = Instant::now() + Duration::from_secs(30);
    while program.runs() {
        assert!(Instant::now() < deadline, "the program did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the process `pid` is a zombie, `None` once nothing of it is left.
fn zombie(pid: u32) -> Option<bool> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
    Some(state == 'Z')
}

#[test]
fn a_closed_editor_or_chooser_is_reaped_without_another_open() {
    let dir = TempDir::new();
    let script = fake_gui(dir.path());
    let mut programs = Programs::new(script, vec!["sh".into()]);
    programs.open(Program::Editor).unwrap();
    programs.open(Program::Chooser).unwrap();
    started(dir.path(), 2);
    let pids = [&programs.editor, &programs.chooser].map(|p| p.as_ref().unwrap().pid);

    std::fs::write(dir.path().join("quit"), "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while pids.iter().any(|&pid| zombie(pid).is_some()) {
        assert!(Instant::now() < deadline, "left as zombies: {pids:?}");
        std::thread::sleep(Duration::from_millis(10));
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

/// Writes the enlarged previews of the four drawings, on a dark and a light background, into
/// the directory named by `CRABRANDR_PREVIEW_DIR`: `cargo test -p crabrandr-gui
/// write_icon_previews -- --ignored`. Each file shows the icon and nothing else.
#[test]
#[ignore = "writes files; run by hand to refresh docs/tray-icon"]
fn write_icon_previews() {
    const ZOOM: u32 = 8;
    let dir = std::path::PathBuf::from(std::env::var_os("CRABRANDR_PREVIEW_DIR").unwrap());
    for size in SIZES {
        for (name, background, colour) in [
            ("dark", [0x22, 0x22, 0x22], GREY),
            ("light", [0xf2, 0xf2, 0xf2], [0x33, 0x33, 0x33]),
        ] {
            let small = icon(size, size, colour).unwrap();
            let mut big = tiny_skia::Pixmap::new(size * ZOOM, size * ZOOM).unwrap();
            for (x, y) in (0..size).flat_map(|x| (0..size).map(move |y| (x, y))) {
                let over = small.pixel(x, y).unwrap();
                let rest = 255 - u32::from(over.alpha());
                let mix = |o: u8, u: u8| (u32::from(o) + u32::from(u) * rest / 255) as u8;
                let pixel = tiny_skia::PremultipliedColorU8::from_rgba(
                    mix(over.red(), background[0]),
                    mix(over.green(), background[1]),
                    mix(over.blue(), background[2]),
                    255,
                )
                .unwrap();
                for (dx, dy) in (0..ZOOM).flat_map(|dx| (0..ZOOM).map(move |dy| (dx, dy))) {
                    let at = ((y * ZOOM + dy) * size * ZOOM + x * ZOOM + dx) as usize;
                    big.pixels_mut()[at] = pixel;
                }
            }
            let file = dir.join(format!("icon-{size}-{name}.png"));
            std::fs::write(file, png(&big)).unwrap();
        }
    }
}

/// A PNG of opaque pixels, with the data stored and not compressed.
fn png(pixmap: &tiny_skia::Pixmap) -> Vec<u8> {
    fn crc(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let (width, height) = (pixmap.width(), pixmap.height());
    let mut raw = Vec::new();
    for row in pixmap.pixels().chunks(width as usize) {
        raw.push(0);
        raw.extend(row.iter().flat_map(|p| [p.red(), p.green(), p.blue()]));
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(i + 1 == blocks.len()));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(*block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let header = [width.to_be_bytes(), height.to_be_bytes()].concat();
    chunk(&mut out, b"IHDR", &[header, vec![8, 2, 0, 0, 0]].concat());
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn a_window_under_16_pixels_keeps_every_outer_stroke_of_both_monitors() {
    for (width, height) in [(15, 15), (14, 14), (13, 13), (12, 12), (15, 19), (12, 30)] {
        let pixmap = icon(width, height, GREY).unwrap();
        for y in 0..height {
            for x in 0..width / 2 {
                assert_eq!(
                    pixmap.pixel(x, y),
                    pixmap.pixel(width - 1 - x, y),
                    "{width}x{height}: ({x}, {y})"
                );
            }
        }
        let solid_in_column = |x: u32| {
            (0..height)
                .filter(|&y| alpha_at(&pixmap, x, y) == 255)
                .count()
        };
        // The outer border of each monitor is a full stroke at the very edge of the window.
        assert!(solid_in_column(0) >= 6, "{width}x{height}: left edge");
        assert!(
            solid_in_column(width - 1) >= 6,
            "{width}x{height}: right edge"
        );
        // The inner border of each monitor, next to the gap, is there too.
        let inner: Vec<u32> = (1..width - 1)
            .filter(|&x| solid_in_column(x) >= 6)
            .collect();
        assert_eq!(inner.len(), 2, "{width}x{height}: {inner:?}");
        // The two monitors have a top and a bottom stroke each.
        let across = |y: u32| {
            (0..width)
                .filter(|&x| alpha_at(&pixmap, x, y) == 255)
                .count()
        };
        let strokes = (0..height).filter(|&y| across(y) >= 6).count();
        assert!(strokes >= 2, "{width}x{height}: {strokes}");
    }
}

#[test]
fn a_narrow_or_low_window_keeps_the_stand_stem_above_the_feet() {
    // The drawing is 10 rows: the stem is the row above the feet.
    for (width, height) in [
        (7, 10),
        (8, 10),
        (9, 10),
        (10, 10),
        (11, 10),
        (12, 10),
        (13, 10),
        (14, 10),
        (15, 10),
        (16, 9),
        (16, 7),
        (16, 4),
        (12, 6),
    ] {
        let pixmap = icon(width, height, GREY).unwrap();
        let solid = |y: u32| -> Vec<u32> {
            (0..width)
                .filter(|&x| alpha_at(&pixmap, x, y) == 255)
                .collect()
        };
        let stem = solid(height - 2);
        let feet = solid(height - 1);
        assert_eq!(stem.len(), 2, "{width}x{height}: stem {stem:?}");
        assert!(
            stem.iter().all(|x| feet.contains(x)),
            "{width}x{height}: stem {stem:?} floats over feet {feet:?}"
        );
    }
}

/// A menu of every preset, twelve profiles, the row for the rest, pause and the editor.
fn long_menu() -> Vec<menu::Entry> {
    let mut items: Vec<Item> = Preset::ALL.iter().map(|&p| Item::Preset(p)).collect();
    items.extend((0..20).map(|n| profile(&format!("p{n:02}"))));
    entries(&choices(items), &Daemon::Running { paused: false }, false)
}

/// Where in a window of `size` showing the menu from `scroll` the pointer reaches `row`.
fn reaches(layout: &Layout, size: (u32, u32), scroll: u32, row: usize) -> bool {
    (0..size.1 as i32).any(|y| layout.row_in_window((5, y), size, scroll) == Some(row))
}

#[test]
fn every_entry_of_a_menu_taller_than_the_monitor_can_be_reached() {
    let menu = long_menu();
    for dpi in [96.0, 144.0, 192.0, 384.0] {
        let layout = renderer(dpi).layout(&menu);
        for monitor in [(1366, 768), (1920, 1080), (800, 480)] {
            let size = layout.window(monitor.0, monitor.1);
            assert!(size.0 <= monitor.0 as u32 && size.1 <= monitor.1 as u32);

            // By the wheel: every row is reached on the way down, and again on the way up.
            for down in [true, false] {
                let mut scroll = if down { 0 } else { layout.height - size.1 };
                let mut missing: Vec<usize> = (0..menu.len()).collect();
                for _ in 0..=menu.len() * 3 {
                    missing.retain(|&row| !reaches(&layout, size, scroll, row));
                    scroll = layout.scrolled(scroll, down, size.1);
                }
                assert_eq!(missing, [0usize; 0], "{dpi} {monitor:?} down={down}");
                let end = if down { layout.height - size.1 } else { 0 };
                assert_eq!(scroll, end);
            }

            // By the keys, both ways around: the selected row is shown whole.
            for down in [true, false] {
                let (mut selected, mut scroll) = (None, 0);
                for _ in 0..menu.len() * 2 {
                    selected = menu::step(&menu, selected, down);
                    let row = selected.unwrap();
                    scroll = layout.reveal(&menu, row, scroll, size.1);
                    let (top, bottom) = layout.rows[row];
                    assert!(
                        scroll <= top && bottom <= scroll + size.1,
                        "{dpi} {monitor:?} row {row} at {top}..{bottom}, shown from {scroll}"
                    );
                }
            }
        }
    }
}

#[test]
fn the_keys_reach_both_ends_of_a_scrolled_menu() {
    let menu = long_menu();
    let layout = renderer(192.0).layout(&menu);
    let size = layout.window(1366, 768);
    assert!(layout.height > size.1);
    let picks = |e: &menu::Entry| e.action.is_some();
    let first = menu.iter().position(picks).unwrap();
    let last = menu.iter().rposition(picks).unwrap();
    // The header above the first and nothing below the last are shown with them.
    assert_eq!(layout.reveal(&menu, first, 500, size.1), 0);
    assert_eq!(
        layout.reveal(&menu, last, 0, size.1),
        layout.height - size.1
    );
}

#[test]
fn outside_the_window_there_is_no_row_however_far_the_menu_goes_on() {
    let layout = renderer(96.0).layout(&long_menu());
    let size = (layout.width, 200);
    let row = layout.row_in_window((5, 199), size, 100);
    assert_eq!(row, layout.row_at(299));
    assert!(row.is_some());
    for at in [(5, 200), (5, -1), (-1, 5), (layout.width as i32, 5)] {
        assert_eq!(layout.row_in_window(at, size, 100), None, "{at:?}");
    }
}

#[test]
fn a_capped_menu_stays_on_the_monitor_near_every_edge() {
    let menu = long_menu();
    let monitor = rect(1920, 0, 1366, 768);
    for dpi in [96.0, 144.0, 192.0] {
        let size = renderer(dpi)
            .layout(&menu)
            .window(monitor.width, monitor.height);
        let (width, height) = (size.0 as i32, size.1 as i32);
        let (right, bottom) = (monitor.x + monitor.width, monitor.y + monitor.height);
        for (x, y) in [
            (monitor.x, monitor.y),
            (right - 22, monitor.y),
            (monitor.x, bottom - 22),
            (right - 22, bottom - 22),
        ] {
            let icon = rect(x, y, 22, 22);
            let (left, top) = menu::place(icon, width, height, monitor);
            assert!(left >= monitor.x && left + width <= right, "{dpi} {icon:?}");
            assert!(top >= monitor.y && top + height <= bottom, "{dpi} {icon:?}");
        }
    }
}

#[test]
fn a_window_shows_its_part_of_the_menu_and_arrows_where_it_goes_on() {
    let menu = long_menu();
    let mut renderer = renderer(96.0);
    let layout = renderer.layout(&menu);
    let whole = renderer.menu(&menu, &layout, None).unwrap();
    let (width, height) = (layout.width, 200);
    let most = layout.height - height;
    let same = renderer.visible(&whole, width, layout.height, 0).unwrap();
    assert_eq!(same.data(), whole.data());

    // The strip at the right edge, where no text goes, near the top and the bottom.
    let arrows = |scroll: u32, shown: &tiny_skia::Pixmap| {
        [0, height - 10].map(|from| {
            (from..from + 10).any(|y| {
                (width - 10..width - 2).any(|x| shown.pixel(x, y) != whole.pixel(x, y + scroll))
            })
        })
    };
    for (scroll, expected) in [
        (0, [false, true]),
        (50, [true, true]),
        (most, [true, false]),
    ] {
        let shown = renderer.visible(&whole, width, height, scroll).unwrap();
        assert_eq!((shown.width(), shown.height()), (width, height));
        assert_eq!(arrows(scroll, &shown), expected, "from {scroll}");
        // Left of them it is the menu from `scroll`.
        assert!(
            (0..height).all(|y| {
                (0..width - 12).all(|x| shown.pixel(x, y) == whole.pixel(x, y + scroll))
            })
        );
    }
}
