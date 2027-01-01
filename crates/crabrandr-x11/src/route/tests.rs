//! The routes against the scripted server of the executor tests, whose driver answers
//! `FAILED` to configures as a dock does.

use std::io;
use std::sync::{Arc, Mutex};

use crabrandr_core::backend::ApplyStep;
use crabrandr_core::model::ConnectorName;

use super::*;
use crate::exec::tests::{Driver, FakeServer, RESIZE, scenarios};
use crate::exec::{FAILED, SendError};
use crate::plan::tests::{
    C0, C1, C2, DP1, DP2, EDP, M1080, M1440, ONE, ROTATE_0, ROTATE_90, dual, layout, light,
    primary, screen, settings, single, triple,
};
use crate::size_check::counted_reach;
use crate::state::CrtcInfo;

/// Applies `layout` as the backend does; returns the result and the routes taken.
fn apply(server: &mut FakeServer, layout: &ResolvedLayout) -> (Result<(), ApplyError>, Vec<Route>) {
    let mut routes = Vec::new();
    let result = by_routes(|route| {
        routes.push(route);
        let (state, screen) = (server.state.clone(), server.screen);
        let requests = route.plan(&state, &screen, layout, server.known)?;
        route.execute(server, &state, &screen, &requests)
    });
    (result, routes)
}

fn shows(server: &FakeServer, layout: &ResolvedLayout) -> bool {
    plan(&server.state, &server.screen, layout, SizeCheck::Sound) == Ok(vec![])
}

/// Fails the first `n` configures that turn something on.
fn first(n: usize) -> Driver {
    let mut left = n;
    Box::new(move |_, _| {
        let fails = left > 0;
        left = left.saturating_sub(1);
        fails
    })
}

fn failed_on(output: &str) -> ApplyError {
    ApplyError::StepFailed {
        output: Some(ConnectorName::new(output)),
        step: ApplyStep::Configure,
        reason: FAILED.into(),
        retryable: true,
    }
}

/// The panel at 1920x1080 and DP-1 at 2560x1440 (the fixture `dual`) to the panel, DP-1 and
/// DP-2, the monitors left of the panel.
fn docked() -> ResolvedLayout {
    layout(&[
        ("DP-1", Some(primary(settings(2560, 1440, 0, 0)))),
        ("DP-2", Some(settings(2560, 1440, 2560, 0))),
        ("eDP-1", Some(settings(1920, 1080, 5120, 0))),
    ])
}

#[test]
fn a_configure_that_fails_once_is_made_on_the_gentle_route() {
    let (state, screen) = dual();
    let mut server = FakeServer::new(&state, &screen);
    server.driver = first(1);
    let (result, routes) = apply(&mut server, &docked());
    assert_eq!(result, Ok(()));
    assert_eq!(routes, [Route::Direct, Route::Gentle]);
    assert!(shows(&server, &docked()));
}

#[test]
fn an_apply_that_works_takes_the_direct_route_alone() {
    let (state, screen) = dual();
    let mut server = FakeServer::new(&state, &screen);
    let (result, routes) = apply(&mut server, &docked());
    assert_eq!((result, routes), (Ok(()), vec![Route::Direct]));
}

#[test]
fn an_output_refused_while_another_holds_its_old_mode_is_lit_on_the_gentle_route() {
    // DP-1 has the large mode and gives it to DP-2: the link takes one of them at a time.
    let (state, screen) = {
        let (mut state, screen) = triple();
        let identity = CrtcInfo::IDENTITY;
        let dp2 = state.outputs[2].id;
        let c2 = state.crtcs[2].id;
        light(&mut state, dp2, c2, M1080, (4480, 0), ROTATE_0, identity);
        (state, screen)
    };
    let swapped = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(1920, 1080, 4480, 0)))),
        ("DP-2", Some(settings(2560, 1440, 1920, 0))),
    ]);
    let on_the_dock = |crtc: u32| crtc != C0;
    let pixels = |state: &RandrState, mode: u32| {
        let mode = state.modes.iter().find(|info| info.id == mode).unwrap();
        u64::from(mode.width) * u64::from(mode.height)
    };
    let link = 2560 * 1440 + 1920 * 1080;
    let mut server = FakeServer::new(&state, &screen);
    server.driver = Box::new(move |state, config| {
        let others: u64 = state
            .crtcs
            .iter()
            .filter(|crtc| crtc.id != config.crtc && crtc.mode != 0 && on_the_dock(crtc.id))
            .map(|crtc| pixels(state, crtc.mode))
            .sum();
        on_the_dock(config.crtc) && others + pixels(state, config.mode) > link
    });
    // The server lists DP-2's CRTC first, so the direct route changes DP-2 while DP-1 still
    // has the large mode.
    server.state.crtcs.swap(1, 2);
    let (result, routes) = apply(&mut server, &swapped);
    assert_eq!(result, Ok(()));
    assert_eq!(routes, [Route::Direct, Route::Gentle]);
    assert!(shows(&server, &swapped));
    assert!(server.fewest_lit >= 1);
}

#[test]
fn an_output_that_always_fails_leaves_the_layout_before_and_a_retryable_error() {
    let (state, screen) = dual();
    let mut server = FakeServer::new(&state, &screen);
    let c2 = state.crtcs[2].id;
    server.driver = Box::new(move |_, config| config.crtc == c2);
    let (result, routes) = apply(&mut server, &docked());
    assert_eq!(result, Err(failed_on("DP-2")));
    assert!(result.unwrap_err().is_retryable());
    assert_eq!(routes, [Route::Direct, Route::Gentle]);
    assert_eq!((server.state, server.screen), (state, screen));
}

#[test]
fn only_a_failed_configure_that_was_undone_is_tried_again() {
    let refused = |step, retryable| ApplyError::StepFailed {
        output: None,
        step,
        reason: "x".into(),
        retryable,
    };
    for error in [
        ApplyError::NoEnabledOutput,
        ApplyError::Rejected {
            output: None,
            reason: "x".into(),
        },
        refused(ApplyStep::Configure, false),
        ApplyError::RollbackFailed {
            output: None,
            step: ApplyStep::Configure,
            reason: FAILED.into(),
            rollback_reason: "x".into(),
        },
        ApplyError::Backend(BackendError::ConnectionLost("x".into())),
    ] {
        let mut routes = Vec::new();
        let result = by_routes(|route| {
            routes.push(route);
            Err(error.clone())
        });
        assert_eq!(result, Err(error));
        assert_eq!(routes, [Route::Direct]);
    }
}

#[test]
fn a_gentle_route_that_cannot_start_leaves_the_error_of_the_direct_one() {
    for cannot in [
        ApplyError::Backend(BackendError::Request("kept changing".into())),
        ApplyError::Rejected {
            output: None,
            reason: "mode not offered".into(),
        },
    ] {
        let result = by_routes(|route| match route {
            Route::Direct => Err(failed_on("DP-1")),
            _ => Err(cannot.clone()),
        });
        assert_eq!(result, Err(failed_on("DP-1")));
    }
    // What the gentle route did to the screen is told as it is.
    let lost = ApplyError::Backend(BackendError::ConnectionLost("x".into()));
    let result = by_routes(|route| match route {
        Route::Direct => Err(failed_on("DP-1")),
        _ => Err(lost.clone()),
    });
    assert_eq!(result, Err(lost));
}

#[test]
fn the_gentle_route_turns_off_what_changes_before_it_lights_anything() {
    for scenario in scenarios() {
        let Ok(requests) = plan_gently(
            &scenario.state,
            &scenario.screen,
            &scenario.layout,
            scenario.server,
        ) else {
            panic!("{}: no plan", scenario.name);
        };
        let configured: Vec<u32> = requests
            .iter()
            .filter_map(|planned| match &planned.request {
                Request::SetCrtcConfig(config) if config.mode != 0 => Some(config.crtc),
                _ => None,
            })
            .collect();
        let lit_before = |crtc: &u32| {
            scenario
                .state
                .crtcs
                .iter()
                .any(|info| info.id == *crtc && info.mode != 0)
        };
        let off = |crtc: &u32| {
            requests.iter().position(|planned| {
                matches!(&planned.request, Request::SetCrtcConfig(config)
                    if config.crtc == *crtc && config.mode == 0)
            })
        };
        let first_on = requests.iter().position(|planned| {
            matches!(&planned.request, Request::SetCrtcConfig(config) if config.mode != 0)
        });
        for (order, crtc) in configured.iter().enumerate() {
            // One may be changed in place, and then it is the first.
            if lit_before(crtc) && order > 0 {
                assert!(off(crtc).is_some(), "{}: {crtc:#x}", scenario.name);
            }
            assert!(
                off(crtc).is_none_or(|at| Some(at) < first_on),
                "{}: {crtc:#x} turned off late",
                scenario.name
            );
        }
    }
}

#[test]
fn an_output_the_layout_keeps_stays_lit_all_the_way_there_and_back() {
    let mut kept = 0;
    for scenario in scenarios() {
        if scenario.route != Route::Gentle {
            continue;
        }
        let (server, result) = scenario.run(|_| {});
        assert_eq!(result, Ok(()));
        // On the same CRTC before and after. Where positions count twice, a size is only set
        // with a CRTC lit that is counted within it, so it has to be within both, either way.
        let counted_within = |crtc: u32| {
            [&scenario.state, &server.state].into_iter().all(|state| {
                let crtc = state.crtcs.iter().find(|info| info.id == crtc).unwrap();
                let mode = state.mode_size(crtc.mode).unwrap();
                let at = (crtc.x, crtc.y);
                let (right, bottom) = counted_reach(mode, at, crtc.rotation, &crtc.transform);
                [&scenario.screen, &server.screen].iter().all(|screen| {
                    i32::from(right) <= i32::from(screen.width)
                        && i32::from(bottom) <= i32::from(screen.height)
                })
            })
        };
        let keeps = scenario.state.outputs.iter().any(|before| {
            before.crtc != 0
                && server
                    .state
                    .outputs
                    .iter()
                    .any(|after| after.id == before.id && after.crtc == before.crtc)
                && (scenario.server == SizeCheck::Sound || counted_within(before.crtc))
        });
        if !keeps || server.sent.is_empty() {
            continue;
        }
        kept += 1;
        assert!(server.fewest_lit >= 1, "{}: dark", scenario.name);
        // Refused at its last configure, all of it undone.
        let last = scenario
            .plan()
            .iter()
            .filter(|planned| planned.step == ApplyStep::Configure)
            .count();
        let mut seen = 0;
        let (server, result) = scenario.run(|server| {
            server.driver = Box::new(move |_, _| {
                seen += 1;
                seen == last
            });
        });
        if last > 0 {
            assert!(result.is_err_and(|error| error.is_retryable()));
            assert_eq!(server.state, scenario.state, "{}", scenario.name);
        }
        assert!(server.fewest_lit >= 1, "{}: dark on undo", scenario.name);
    }
    assert!(kept >= 20, "only {kept} layouts keep an output");
}

#[test]
fn the_panel_is_the_output_kept_lit_when_every_output_changes() {
    let (state, screen) = dual();
    let requests = plan_gently(&state, &screen, &docked(), SizeCheck::Sound).unwrap();
    let steps: Vec<(ApplyStep, Option<&str>)> = requests
        .iter()
        .filter(|planned| planned.step != ApplyStep::Scale)
        .map(|planned| {
            let output = planned.output.as_ref().map(ConnectorName::as_str);
            (planned.step, output)
        })
        .collect();
    assert_eq!(
        steps,
        [
            (ApplyStep::Disable, Some("DP-1")),
            (ApplyStep::ScreenSize, None),
            (ApplyStep::Configure, Some("eDP-1")),
            (ApplyStep::Configure, Some("DP-1")),
            (ApplyStep::Configure, Some("DP-2")),
        ]
    );
}

#[test]
fn a_monitor_that_is_gone_does_not_count_as_lit() {
    // DP-1 was unplugged, X11 left it on its CRTC and so does the layout; the panel changes.
    let (mut state, screen) = dual();
    state.outputs[1].connection = 1;
    let changed = layout(&[
        ("eDP-1", Some(primary(settings(1280, 720, 0, 0)))),
        ("DP-1", Some(settings(2560, 1440, 1920, 0))),
    ]);
    let mut server = FakeServer::new(&state, &screen);
    let requests = plan_gently(&state, &screen, &changed, SizeCheck::Sound).unwrap();
    let result = Route::Gentle.execute(&mut server, &state, &screen, &requests);
    assert_eq!(result, Ok(()));
    assert!(server.fewest_lit >= 1, "the panel went dark");
}

#[test]
fn an_output_changed_in_place_gets_a_screen_that_fits_both_its_shapes() {
    // Alone, from landscape to portrait: neither fits the size of the other.
    let (state, landscape) = single();
    let portrait = layout(&[(
        "eDP-1",
        Some(crabrandr_core::model::OutputSettings {
            rotation: crabrandr_core::model::Rotation::Left,
            ..settings(1920, 1080, 0, 0)
        }),
    )]);
    let mut server = FakeServer::new(&state, &landscape);
    let requests = plan_gently(&state, &landscape, &portrait, SizeCheck::Sound).unwrap();
    let sizes: Vec<(u16, u16)> = requests
        .iter()
        .filter_map(|planned| match planned.request {
            Request::SetScreenSize { width, height, .. } => Some((width, height)),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, [(1920, 1920), (1080, 1920)]);
    let result = Route::Gentle.execute(&mut server, &state, &landscape, &requests);
    assert_eq!(result, Ok(()));
    assert_eq!(server.fewest_lit, 1);
    assert_eq!((server.screen.width, server.screen.height), (1080, 1920));
}

#[test]
fn the_log_line_names_what_was_refused_and_the_route() {
    let mut state = single().0;
    light(
        &mut state,
        DP1,
        C1,
        M1080,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    let requests = plan(&state, &screen(3840, 1080), &docked(), SizeCheck::Sound).unwrap();
    let dp1 = requests
        .iter()
        .find(|planned| {
            planned.step == ApplyStep::Configure
                && planned.output == Some(ConnectorName::new("DP-1"))
        })
        .unwrap();
    assert_eq!(
        refusal(Route::Gentle, &state, dp1, FAILED),
        "gentle route: step 'configure' refused for DP-1 at 2560x1440 59.951 Hz, \
         position 0,0, CRTC 49: the server answered FAILED"
    );
}

/// What is logged, in memory.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_refused_configure_is_logged_once_with_its_route() {
    let logs = Logs::default();
    let subscriber = |writer: Logs| {
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish()
    };
    // With a single dispatcher, `tracing` lets the thread that reaches a log line first, which
    // may be another test's, decide for all whether it is wanted.
    let _other = tracing::Dispatch::new(subscriber(Logs::default()));
    let _guard = tracing::dispatcher::set_default(&subscriber(logs.clone()).into());
    let (state, screen) = dual();
    let mut server = FakeServer::new(&state, &screen);
    server.driver = first(1);
    let (result, _) = apply(&mut server, &docked());
    assert_eq!(result, Ok(()));
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(logged.matches("refused for").count(), 1, "{logged}");
    let line = "direct route: step 'configure' refused for ";
    assert!(logged.contains(line), "{logged}");
}

/// Cannot turn any CRTC off.
struct NeverOff;

impl Sender for NeverOff {
    fn send(&mut self, request: &Request) -> Result<(), SendError> {
        match request {
            Request::SetCrtcConfig(config) if config.mode == 0 => Err(SendError::Failed),
            _ => Ok(()),
        }
    }
}

#[test]
fn a_failure_to_turn_something_off_takes_no_other_route() {
    let (state, screen) = dual();
    let alone = layout(&[("eDP-1", Some(primary(settings(1920, 1080, 0, 0))))]);
    let mut routes = Vec::new();
    let result = by_routes(|route| {
        routes.push(route);
        let requests = route.plan(&state, &screen, &alone, SizeCheck::Sound)?;
        route.execute(&mut NeverOff, &state, &screen, &requests)
    });
    let error = result.unwrap_err();
    assert!(
        matches!(
            &error,
            ApplyError::StepFailed {
                step: ApplyStep::Disable,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(!error.is_retryable());
    assert_eq!(routes, [Route::Direct]);
}

#[test]
fn without_a_panel_the_primary_output_is_the_one_kept_lit() {
    let (mut state, screen) = triple();
    state.primary = DP2;
    let smaller = layout(&[
        ("DP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-2", Some(primary(settings(1920, 1080, 1920, 0)))),
    ]);
    let requests = plan_gently(&state, &screen, &smaller, SizeCheck::Sound).unwrap();
    let off: Vec<_> = requests
        .iter()
        .filter(|planned| planned.step == ApplyStep::Disable)
        .filter_map(|planned| planned.output.as_ref().map(ConnectorName::as_str))
        .collect();
    assert!(off.contains(&"DP-1"), "{off:?}");
    assert!(!off.contains(&"DP-2"), "{off:?}");
}

/// A layout with DP-2 rotated, as on the hardware of the issue.
fn portrait(x: i32) -> crabrandr_core::model::OutputSettings {
    crabrandr_core::model::OutputSettings {
        rotation: crabrandr_core::model::Rotation::Left,
        ..settings(2560, 1440, x, 0)
    }
}

/// The panel, DP-1 beside it and DP-2 rotated at the right, 5920x2560.
fn desk() -> (RandrState, ScreenInfo) {
    let (mut state, _) = dual();
    let identity = CrtcInfo::IDENTITY;
    light(&mut state, DP2, C2, M1440, (4480, 0), ROTATE_90, identity);
    (state, screen(5920, 2560))
}

fn desk_layout() -> ResolvedLayout {
    layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ("DP-2", Some(portrait(4480))),
    ])
}

/// The panel off and both monitors from x = 0, 4000x2560.
fn lid_closed() -> ResolvedLayout {
    layout(&[
        ("eDP-1", None),
        ("DP-1", Some(primary(settings(2560, 1440, 0, 560)))),
        ("DP-2", Some(portrait(2560))),
    ])
}

/// The preset of that name: 5120x1440, nothing rotated.
fn external_only() -> ResolvedLayout {
    layout(&[
        ("eDP-1", None),
        ("DP-1", Some(primary(settings(2560, 1440, 0, 0)))),
        ("DP-2", Some(settings(2560, 1440, 2560, 0))),
    ])
}

fn size_refused() -> ApplyError {
    ApplyError::StepFailed {
        output: None,
        step: ApplyStep::ScreenSize,
        reason: RESIZE.into(),
        retryable: false,
    }
}

/// A server that shows `layout`, reached from the desk, and refuses a resize while a moved
/// CRTC is lit.
fn showing(layout: &ResolvedLayout) -> FakeServer {
    let (state, screen) = desk();
    let mut server = FakeServer::new(&state, &screen);
    assert_eq!(apply(&mut server, layout).0, Ok(()));
    let mut server = FakeServer::new(&server.state, &server.screen);
    server.resizer = Box::new(|_, moved| moved);
    server
}

#[test]
fn a_smaller_screen_refused_while_moved_outputs_are_lit_is_set_on_the_dark_route() {
    for wanted in [lid_closed(), external_only()] {
        let mut server = showing(&desk_layout());
        let (result, routes) = apply(&mut server, &wanted);
        assert_eq!(result, Ok(()));
        assert_eq!(routes, [Route::Direct, Route::Dark]);
        assert!(shows(&server, &wanted));
    }
}

#[test]
fn the_dark_route_turns_all_off_then_resizes_then_lights_one_at_a_time() {
    let (state, screen) = desk();
    for wanted in [lid_closed(), external_only()] {
        let requests = plan_dark(&state, &screen, &wanted).unwrap();
        let steps: Vec<(ApplyStep, Option<&str>)> = requests
            .iter()
            .filter(|planned| planned.step != ApplyStep::Scale)
            .map(|planned| {
                let output = planned.output.as_ref().map(ConnectorName::as_str);
                (planned.step, output)
            })
            .collect();
        assert_eq!(
            steps,
            [
                (ApplyStep::Disable, Some("eDP-1")),
                (ApplyStep::Disable, Some("DP-1")),
                (ApplyStep::Disable, Some("DP-2")),
                (ApplyStep::ScreenSize, None),
                (ApplyStep::Configure, Some("DP-1")),
                (ApplyStep::Configure, Some("DP-2")),
            ]
        );
    }
}

#[test]
fn the_way_back_to_the_desk_with_the_panel_works() {
    for from in [lid_closed(), external_only()] {
        let mut server = showing(&from);
        let (result, routes) = apply(&mut server, &desk_layout());
        assert_eq!(result, Ok(()));
        // The larger screen comes before the outputs move, so nothing is refused.
        assert_eq!(routes, [Route::Direct]);
        assert!(shows(&server, &desk_layout()));
    }
}

#[test]
fn a_size_that_is_always_refused_leaves_the_layout_before() {
    let (state, screen) = desk();
    for wanted in [lid_closed(), external_only()] {
        let mut server = FakeServer::new(&state, &screen);
        server.resizer = Box::new(|_, _| true);
        let (result, routes) = apply(&mut server, &wanted);
        assert_eq!(result, Err(size_refused()));
        assert_eq!(routes, [Route::Direct, Route::Dark]);
        assert_eq!((server.state, server.screen), (state.clone(), screen));
    }
}

#[test]
fn a_size_refused_on_the_gentle_route_is_set_on_the_dark_one() {
    // DP-2 fails once, so the gentle route is taken, which changes DP-1 in place first.
    let mut server = showing(&desk_layout());
    let mut left = 1;
    server.driver = Box::new(move |_, config| {
        let fails = config.crtc == C2 && left > 0;
        left -= i32::from(fails);
        fails
    });
    let (result, routes) = apply(&mut server, &lid_closed());
    assert_eq!(result, Ok(()));
    assert_eq!(routes, [Route::Direct, Route::Gentle, Route::Dark]);
    assert!(shows(&server, &lid_closed()));
}

#[test]
fn a_size_refused_in_the_rollback_is_set_with_every_output_off() {
    // On the way back to the desk the screen grows first and the outputs move after it.
    // DP-2 always fails, and by then DP-1 is moved.
    let mut server = showing(&lid_closed());
    server.driver = Box::new(|_, config| config.crtc == C2 && config.x == 4480);
    let before = (server.state.clone(), server.screen);
    let (result, routes) = apply(&mut server, &desk_layout());
    assert_eq!(result, Err(failed_on("DP-2")));
    assert_eq!(routes, [Route::Direct, Route::Gentle]);
    assert_eq!((server.state, server.screen), before);
}

#[test]
fn a_size_never_accepted_in_the_rollback_does_not_leave_the_screen_dark() {
    // To a smaller screen: DP-2 fails on the dark route, and the old size is refused from
    // then on. What was lit fits the size there is; the layout before does not.
    let mut server = showing(&desk_layout());
    server.resizer = Box::new(|number, moved| moved || number > 1);
    let mut dark = false;
    server.driver = Box::new(move |state, config| {
        dark |= state.crtcs.iter().all(|crtc| crtc.mode == 0);
        dark && config.crtc == C2
    });
    let (result, routes) = apply(&mut server, &lid_closed());
    assert_eq!(routes, [Route::Direct, Route::Dark]);
    let Err(ApplyError::RollbackFailed {
        output,
        rollback_reason,
        ..
    }) = result
    else {
        panic!("{result:?}");
    };
    assert_eq!(output, Some(ConnectorName::new("DP-2")));
    assert_eq!(
        rollback_reason,
        format!(
            "undoing step 'screen size': {RESIZE}; with every output off first: \
             undoing step 'screen size': {RESIZE}"
        )
    );
    assert_eq!(server.screen.width, 4000);
    assert_eq!(server.lit(), 1, "the screen stays dark");

    // The same when no output could be lit at the new size.
    let mut server = showing(&desk_layout());
    server.resizer = Box::new(|number, moved| moved || number > 1);
    let mut dark = false;
    let mut left = 1;
    server.driver = Box::new(move |state, _| {
        dark |= state.crtcs.iter().all(|crtc| crtc.mode == 0);
        let fails = dark && left > 0;
        left -= i32::from(fails);
        fails
    });
    let (result, _) = apply(&mut server, &lid_closed());
    assert!(
        matches!(result, Err(ApplyError::RollbackFailed { .. })),
        "{result:?}"
    );
    assert_eq!(server.lit(), 3, "the screen stays dark");

    // To a larger screen the layout before fits, so all of it is back but the size.
    let mut server = showing(&lid_closed());
    server.resizer = Box::new(|number, _| number > 0);
    server.driver = Box::new(|_, config| config.crtc == C2 && config.x == 4480);
    let before = server.state.clone();
    let (result, _) = apply(&mut server, &desk_layout());
    assert!(
        matches!(result, Err(ApplyError::RollbackFailed { .. })),
        "{result:?}"
    );
    assert_eq!(server.state, before);
    assert_eq!(server.screen.width, 5920);
}

/// `state` with what the CRTCs `a` and `b` show swapped.
fn swapped(mut state: RandrState, a: u32, b: u32) -> RandrState {
    let other = |id: u32| match id {
        id if id == a => b,
        id if id == b => a,
        id => id,
    };
    for crtc in &mut state.crtcs {
        crtc.id = other(crtc.id);
    }
    state.crtcs.sort_by_key(|crtc| crtc.id);
    for output in &mut state.outputs {
        output.crtc = other(output.crtc);
    }
    state
}

fn is_off(state: &RandrState, crtc: u32) -> bool {
    state
        .crtcs
        .iter()
        .any(|info| info.id == crtc && info.mode == 0)
}

#[test]
fn an_output_that_fails_once_it_was_off_does_not_keep_the_others_dark() {
    // DP-2 is on the first CRTC of the two, so it is lit before DP-1 fails, and undone after.
    let (state, screen) = desk();
    let state = swapped(state, C1, C2);
    for wanted in [lid_closed(), external_only()] {
        let mut server = FakeServer::new(&state, &screen);
        server.resizer = Box::new(|_, moved| moved);
        server.driver =
            Box::new(|state, config| config.outputs.contains(&DP1) && is_off(state, config.crtc));
        let (result, routes) = apply(&mut server, &wanted);
        assert_eq!(routes, [Route::Direct, Route::Dark]);
        assert_eq!(
            result,
            Err(ApplyError::RollbackFailed {
                output: Some(ConnectorName::new("DP-1")),
                step: ApplyStep::Configure,
                reason: FAILED.into(),
                rollback_reason: format!("undoing step 'configure' on DP-1: {FAILED}"),
            })
        );
        let lit = |server: &FakeServer| -> Vec<u32> {
            let outputs = server.state.outputs.iter();
            outputs
                .filter(|output| output.crtc != 0)
                .map(|output| output.id)
                .collect()
        };
        assert_eq!(lit(&server), [EDP, DP2], "all but DP-1 are back");
        assert_eq!(server.screen, screen);
        // The engine applies the layout before again; that cannot work, but darkens nothing.
        let (result, _) = apply(&mut server, &desk_layout());
        assert!(result.is_err());
        assert_eq!(lit(&server), [EDP, DP2]);
    }
}

#[test]
fn a_monitor_that_is_gone_does_not_keep_the_others_dark() {
    // DP-1 was unplugged but is still on its CRTC, and lights; DP-2, the only one anybody
    // sees, is refused where it was once the screen was dark.
    let mut server = showing(&lid_closed());
    server.state.outputs[1].connection = 1;
    let (state, screen) = (server.state.clone(), server.screen);
    let requests = plan_dark(&state, &screen, &external_only()).unwrap();
    let mut configures = 0;
    server.driver = Box::new(move |_, config| {
        configures += i32::from(config.crtc == C2);
        config.crtc == C2 && (configures == 1 || config.x == 2560)
    });
    let result = Route::Dark.execute(&mut server, &state, &screen, &requests);
    assert!(
        matches!(result, Err(ApplyError::RollbackFailed { .. })),
        "{result:?}"
    );
    assert_eq!(server.lit(), 1, "nothing to see");
}

#[test]
fn outputs_that_light_only_later_get_the_places_they_had() {
    // Everything fails to light at first: DP-1 in the new layout, then all three in the undo.
    let (state, screen) = desk();
    let mut server = FakeServer::new(&state, &screen);
    server.driver = first(4);
    let requests = plan_dark(&state, &screen, &lid_closed()).unwrap();
    let result = Route::Dark.execute(&mut server, &state, &screen, &requests);
    assert!(
        matches!(result, Err(ApplyError::RollbackFailed { .. })),
        "{result:?}"
    );
    assert_eq!((server.state, server.screen), (state, screen));
}

#[test]
fn what_is_lit_is_not_turned_off_to_restore_a_layout_that_cannot_be_had() {
    // To the desk the screen grows and the outputs move. DP-2 fails there, DP-1 does not go
    // back, and so neither does the size. DP-1 would not light again once it is off.
    let mut server = showing(&lid_closed());
    server.driver = Box::new(|state, config| match config.crtc {
        C1 => config.x == 0 || is_off(state, C1),
        C2 => config.x == 4480,
        _ => false,
    });
    let (result, routes) = apply(&mut server, &desk_layout());
    assert_eq!(routes, [Route::Direct]);
    assert!(
        matches!(result, Err(ApplyError::RollbackFailed { .. })),
        "{result:?}"
    );
    assert!(!is_off(&server.state, C1) && !is_off(&server.state, C2));
}

/// What the lit CRTCs show in `state`, and are to show in `layout`.
fn known_configs(
    state: &RandrState,
    screen: &ScreenInfo,
    layout: &ResolvedLayout,
) -> Vec<CrtcConfig> {
    let mut server = FakeServer::new(state, screen);
    assert_eq!(apply(&mut server, layout).0, Ok(()));
    let shown = |state: &RandrState| -> Vec<CrtcConfig> {
        let lit = state.crtcs.iter().filter(|crtc| crtc.mode != 0);
        lit.map(|crtc| CrtcConfig {
            crtc: crtc.id,
            x: crtc.x,
            y: crtc.y,
            mode: crtc.mode,
            rotation: crtc.rotation,
            outputs: state
                .outputs
                .iter()
                .filter(|output| output.crtc == crtc.id)
                .map(|output| output.id)
                .collect(),
        })
        .collect()
    };
    [shown(state), shown(&server.state)].concat()
}

/// When the driver fails to light an output.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fails {
    Never,
    /// Once it is off.
    OnceOff,
    /// Once the whole screen was dark.
    OnceDark,
    /// Anywhere but where the layout before has it.
    Elsewhere,
    /// Where the layout before has it.
    Back,
    Always,
}

#[test]
fn no_combination_of_failures_leaves_dark_what_can_be_lit() {
    use Fails::*;
    let (desk_state, desk_screen) = desk();
    let mut starts = Vec::new();
    for state in [desk_state.clone(), swapped(desk_state, C1, C2)] {
        for (from, to) in [
            (desk_layout(), lid_closed()),
            (desk_layout(), external_only()),
            (lid_closed(), desk_layout()),
            (external_only(), desk_layout()),
        ] {
            let mut server = FakeServer::new(&state, &desk_screen);
            assert_eq!(apply(&mut server, &from).0, Ok(()));
            starts.push((server.state, server.screen, from, to));
        }
    }
    let modes = [Never, OnceOff, OnceDark, Elsewhere, Back, Always];
    let resizers: [fn(usize, bool) -> bool; 5] = [
        |_, _| false,
        |_, moved| moved,
        |_, _| true,
        |number, _| number > 0,
        |number, moved| moved || number > 1,
    ];
    let (mut cases, mut dark) = (0, 0);
    for (start, (state, screen, from, to)) in starts.iter().enumerate() {
        for combination in 0..modes.len().pow(3) {
            let fails = [0, 1, 2].map(|at| modes[combination / modes.len().pow(at) % modes.len()]);
            for (number, resizer) in resizers.into_iter().chain([resizers[0]]).enumerate() {
                let mut server = FakeServer::new(state, screen);
                if number == resizers.len() {
                    server.checks = SizeCheck::CountsTwice;
                    server.known = SizeCheck::CountsTwice;
                }
                server.resizer = Box::new(resizer);
                let before = state.clone();
                let mut was_dark = false;
                server.driver = Box::new(move |state, config| {
                    was_dark |= state.crtcs.iter().all(|crtc| crtc.mode == 0);
                    let back = before.crtcs.iter().any(|crtc| {
                        crtc.id == config.crtc
                            && (crtc.x, crtc.y, crtc.mode, crtc.rotation)
                                == (config.x, config.y, config.mode, config.rotation)
                    });
                    [EDP, DP1, DP2].iter().zip(fails).any(|(output, fails)| {
                        config.outputs.contains(output)
                            && match fails {
                                Never => false,
                                OnceOff => is_off(state, config.crtc),
                                OnceDark => was_dark,
                                Elsewhere => !back,
                                Back => back,
                                Always => true,
                            }
                    })
                });
                let what = format!("start {start}, {fails:?}, resizer {number}");
                cases += 1;
                // The apply, then the layout before again, as the engine does.
                for (turn, layout) in [to, from].into_iter().enumerate() {
                    let (result, _) = apply(&mut server, layout);
                    if server.lit() > 0 {
                        continue;
                    }
                    assert!(
                        matches!(result, Err(ApplyError::RollbackFailed { .. })),
                        "{what}: dark without a word: {result:?}"
                    );
                    dark += 1;
                    // Nothing can be lit: not one output of either layout, there or at 0,0.
                    for config in known_configs(state, screen, to) {
                        let at_origin = CrtcConfig {
                            x: 0,
                            y: 0,
                            ..config.clone()
                        };
                        for config in [config, at_origin] {
                            let request = Request::SetCrtcConfig(config);
                            assert!(
                                server.send(&request).is_err(),
                                "{what}, apply {turn}: {request:?}"
                            );
                        }
                    }
                    break;
                }
            }
        }
    }
    // Those where every output is refused; more would mean the sweep tests little.
    assert!(dark > 0 && dark * 10 < cases, "{dark} of {cases} dark");
}

#[test]
fn an_apply_cut_short_on_the_dark_route_can_be_taken_back() {
    // What the apply record is for (SPEC §7 case 11): the layout before is applied again.
    let (state, screen) = desk();
    for wanted in [lid_closed(), external_only()] {
        let requests = plan_dark(&state, &screen, &wanted).unwrap();
        for sent in 0..=requests.len() {
            let mut server = FakeServer::new(&state, &screen);
            for planned in &requests[..sent] {
                server.send(&planned.request).unwrap();
            }
            server.resizer = Box::new(|_, moved| moved);
            let (result, _) = apply(&mut server, &desk_layout());
            assert_eq!(result, Ok(()), "after {sent}");
            assert!(shows(&server, &desk_layout()), "after {sent}");
        }
    }
}

/// The panel shown at half its size, unchanged, and DP-1 beside it, which goes off: what is
/// left covers 960x540, but the server counts the panel as 1920x1080.
fn halved() -> (RandrState, ScreenInfo, ResolvedLayout) {
    let (mut state, _) = single();
    let half = [ONE / 2, 0, 0, 0, ONE / 2, 0, 0, 0, ONE];
    let identity = CrtcInfo::IDENTITY;
    light(
        &mut state,
        crate::plan::tests::EDP,
        C0,
        M1080,
        (0, 0),
        ROTATE_0,
        half,
    );
    light(&mut state, DP1, C1, M1440, (960, 0), ROTATE_0, identity);
    let panel = crabrandr_core::model::OutputSettings {
        scale: crabrandr_core::model::Scale::uniform(0.5).unwrap(),
        ..settings(1920, 1080, 0, 0)
    };
    (
        state,
        screen(3520, 1440),
        layout(&[("eDP-1", Some(panel)), ("DP-1", None)]),
    )
}

#[test]
fn an_output_scaled_below_1_does_not_keep_the_screen_from_its_size() {
    let (state, screen, wanted) = halved();
    let mut server = FakeServer::new(&state, &screen);
    let (result, routes) = apply(&mut server, &wanted);
    assert_eq!(result, Ok(()));
    assert_eq!(routes, [Route::Direct, Route::Dark]);
    assert_eq!((server.screen.width, server.screen.height), (960, 540));
}

/// The lines logged while `run` runs.
fn logged(run: impl FnOnce()) -> String {
    let logs = Logs::default();
    let subscriber = |writer: Logs| {
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish()
    };
    // See `a_refused_configure_is_logged_once_with_its_route`.
    let _other = tracing::Dispatch::new(subscriber(Logs::default()));
    let _guard = tracing::dispatcher::set_default(&subscriber(logs.clone()).into());
    run();
    String::from_utf8(logs.0.lock().unwrap().clone()).unwrap()
}

#[test]
fn the_log_tells_a_driver_that_cannot_resize_from_an_output_that_does_not_fit() {
    let log = logged(|| {
        let mut server = showing(&desk_layout());
        apply(&mut server, &lid_closed()).0.unwrap();
    });
    let line = format!(
        "direct route: step 'screen size' refused for 4000x2560: {RESIZE}; \
         lit CRTCs at 4000x2560: \
         DP-1 on CRTC 49: 2560x1440 59.951 Hz, position 0,560, reaches 2560,2000, fits; \
         DP-2 on CRTC 50: 2560x1440 59.951 Hz, position 2560,0, rotated left, \
         reaches 4000,2560, fits. every lit CRTC fits, so the driver could not resize; \
         the server has what it was sent"
    );
    assert!(log.contains(&line), "{log}");

    let log = logged(|| {
        let (state, screen, wanted) = halved();
        let mut server = FakeServer::new(&state, &screen);
        apply(&mut server, &wanted).0.unwrap();
    });
    let line = "eDP-1 on CRTC 48: 1920x1080 60 Hz, position 0,0, scaled 0.5x0.5, \
                reaches 1920,1080, does not fit. past the new size: eDP-1 on CRTC 48; \
                the server has what it was sent";
    assert!(log.contains(line), "{log}");
}

#[test]
fn a_size_refused_in_the_rollback_is_logged_as_such() {
    let log = logged(|| {
        let mut server = showing(&lid_closed());
        server.driver = Box::new(|_, config| config.crtc == C2 && config.x == 4480);
        apply(&mut server, &desk_layout()).0.unwrap_err();
    });
    let line =
        "restoring the layout before: direct route: step 'screen size' refused for 4000x2560";
    assert!(log.contains(line), "{log}");
}

#[test]
fn the_explanation_names_what_differs_from_what_was_sent() {
    use crate::exec::Expected;
    use crate::shown::{Panning, Shown};
    let (state, _) = desk();
    let sent: Vec<Expected> = state
        .crtcs
        .iter()
        .filter(|crtc| crtc.id != C0)
        .map(|crtc| Expected {
            config: CrtcConfig {
                crtc: crtc.id,
                x: if crtc.id == C1 { 0 } else { crtc.x },
                y: crtc.y,
                mode: crtc.mode,
                rotation: crtc.rotation,
                outputs: vec![if crtc.id == C1 { DP1 } else { DP2 }],
            },
            transform: crtc.transform,
        })
        .collect();
    let shown = Shown {
        state,
        panning: vec![Panning {
            crtc: C2,
            left: 0,
            top: 0,
            width: 5920,
            height: 2560,
        }],
    };
    let text = explain(Some(&shown), &sent, 4000, 2560, SizeCheck::Sound);
    for part in [
        "eDP-1 on CRTC 48: 1920x1080 60 Hz, position 0,0, reaches 1920,1080, fits (but sent off)",
        "position 1920,0, reaches 4480,1440, does not fit (but sent position 0,0)",
        "rotated left, panning 5920x2560+0+0, reaches 5920,2560, does not fit.",
        "past the new size: DP-1 on CRTC 49, DP-2 on CRTC 50",
        "the server does not have what it was sent",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(
        explain(None, &sent, 4000, 2560, SizeCheck::Sound),
        "the CRTCs could not be read back"
    );
}

/// The panel and both monitors side by side, as the server starts at a login: 7040x1440.
fn login() -> (RandrState, ScreenInfo) {
    triple()
}

/// A server that checks sizes as xorg-server 26.1 and shows what `state` and `screen` say.
fn counting_twice(state: &RandrState, screen: &ScreenInfo, known: SizeCheck) -> FakeServer {
    let mut server = FakeServer::new(state, screen);
    server.checks = SizeCheck::CountsTwice;
    server.known = known;
    server
}

/// The state and screen of `layout`, reached from the desk.
fn at(layout: &ResolvedLayout) -> (RandrState, ScreenInfo) {
    let (state, screen) = desk();
    let mut server = FakeServer::new(&state, &screen);
    assert_eq!(apply(&mut server, layout).0, Ok(()));
    (server.state, server.screen)
}

#[test]
fn a_server_known_to_count_twice_refuses_nothing_and_configures_each_output_once() {
    // From, to, and the CRTCs turned off and configured. Then how many were when the server
    // was not known to count twice: turned off, configured, rollback included.
    let alone = layout(&[("eDP-1", Some(primary(settings(1920, 1080, 0, 0))))]);
    type Case = (
        &'static str,
        (RandrState, ScreenInfo),
        ResolvedLayout,
        &'static [u32],
        &'static [u32],
        (usize, usize),
    );
    let cases: [Case; 6] = [
        (
            "login to desk",
            login(),
            desk_layout(),
            &[C1, C2],
            &[C1, C2],
            (4, 4),
        ),
        (
            "desk to external only",
            desk(),
            external_only(),
            &[C0, C2],
            &[C1, C2],
            (4, 5),
        ),
        (
            "desk to lid closed",
            desk(),
            lid_closed(),
            &[C0, C2],
            &[C1, C2],
            (4, 7),
        ),
        (
            "external only to desk",
            at(&external_only()),
            desk_layout(),
            &[C2],
            &[C0, C1, C2],
            (2, 3),
        ),
        (
            "lid closed to desk",
            at(&lid_closed()),
            desk_layout(),
            &[C2],
            &[C0, C1, C2],
            (2, 3),
        ),
        ("desk to panel", desk(), alone, &[C1, C2], &[], (2, 0)),
    ];
    for (name, (state, screen), wanted, off, on, before) in cases {
        let mut server = counting_twice(&state, &screen, SizeCheck::CountsTwice);
        let (result, routes) = apply(&mut server, &wanted);
        assert_eq!((result, routes), (Ok(()), vec![Route::Direct]), "{name}");
        assert_eq!(server.refusals, [], "{name}");
        assert!(shows(&server, &wanted), "{name}");
        let sorted = |mut crtcs: Vec<u32>| {
            crtcs.sort_unstable();
            crtcs
        };
        assert_eq!(sorted(server.turned_off), off, "{name}: turned off");
        assert_eq!(sorted(server.configured), on, "{name}: configured");

        let mut server = counting_twice(&state, &screen, SizeCheck::Sound);
        assert_eq!(apply(&mut server, &wanted).0, Ok(()), "{name}");
        let spent = (server.turned_off.len(), server.configured.len());
        assert_eq!(spent, before, "{name}: before");
    }
}

#[test]
fn at_a_login_the_panel_stays_lit_where_positions_count_twice() {
    let (state, screen) = login();
    let requests = plan(&state, &screen, &desk_layout(), SizeCheck::CountsTwice).unwrap();
    let steps: Vec<(ApplyStep, Option<&str>)> = requests
        .iter()
        .filter(|planned| planned.step != ApplyStep::Scale)
        .map(|planned| {
            let output = planned.output.as_ref().map(ConnectorName::as_str);
            (planned.step, output)
        })
        .collect();
    assert_eq!(
        steps,
        [
            (ApplyStep::Disable, Some("DP-1")),
            (ApplyStep::Disable, Some("DP-2")),
            (ApplyStep::ScreenSize, None),
            (ApplyStep::Configure, Some("DP-1")),
            (ApplyStep::Configure, Some("DP-2")),
        ]
    );
}

#[test]
fn no_route_switches_an_output_twice_or_is_refused_where_positions_count_twice() {
    let mut careful = 0;
    for scenario in scenarios() {
        if scenario.server != SizeCheck::CountsTwice {
            continue;
        }
        let (server, result) = scenario.run(|_| {});
        assert_eq!(result, Ok(()), "{}", scenario.name);
        assert_eq!(server.refusals, [], "{}", scenario.name);
        for crtcs in [&server.turned_off, &server.configured] {
            let once = crtcs.iter().collect::<std::collections::BTreeSet<_>>();
            assert_eq!(once.len(), crtcs.len(), "{}: {crtcs:x?}", scenario.name);
        }
        let ordinary = scenario
            .route
            .plan(
                &scenario.state,
                &scenario.screen,
                &scenario.layout,
                SizeCheck::Sound,
            )
            .unwrap();
        careful += usize::from(ordinary != scenario.plan());
    }
    assert!(careful >= 8, "only {careful} plans differ");
}

#[test]
fn a_server_that_may_count_twice_is_told_by_its_first_refusal() {
    let (state, screen) = login();
    let mut server = counting_twice(&state, &screen, SizeCheck::Unknown);
    let log = logged(|| {
        let (result, routes) = apply(&mut server, &desk_layout());
        assert_eq!((result, routes), (Ok(()), vec![Route::Direct, Route::Dark]));
    });
    let line = "every lit CRTC fits, but this X server counts positions twice: \
                DP-1 on CRTC 49 counted to 6400,1440; the server has what it was sent";
    assert!(log.contains(line), "{log}");
    assert!(!log.contains("the driver could not resize"), "{log}");
    assert_eq!(server.known, SizeCheck::CountsTwice);
    assert_eq!(server.refusals.len(), 1);
    // From then on it is known.
    for wanted in [lid_closed(), desk_layout(), external_only()] {
        let (result, routes) = apply(&mut server, &wanted);
        assert_eq!((result, routes), (Ok(()), vec![Route::Direct]));
    }
    assert_eq!(server.refusals.len(), 1);
}

#[test]
fn a_refusal_the_count_does_not_explain_tells_nothing_of_the_server() {
    // To the panel alone at 0,0: that counts as it is.
    let (state, screen) = desk();
    let alone = layout(&[("eDP-1", Some(primary(settings(1920, 1080, 0, 0))))]);
    let mut server = FakeServer::new(&state, &screen);
    server.known = SizeCheck::Unknown;
    server.resizer = Box::new(|number, _| number == 0);
    let log = logged(|| assert_eq!(apply(&mut server, &alone).0, Ok(())));
    assert!(log.contains("so the driver could not resize"), "{log}");
    assert_eq!(server.known, SizeCheck::Unknown);
}

#[test]
fn where_it_is_not_known_the_careful_plan_is_taken_only_if_it_costs_nothing() {
    use SizeCheck::*;
    let planned = |(state, screen): &(RandrState, ScreenInfo), wanted: &ResolvedLayout| {
        [Sound, CountsTwice, Unknown].map(|check| plan(state, screen, wanted, check).unwrap())
    };
    // DP-1 can move before the resize as well as after it.
    let [sound, twice, unknown] = planned(&dual(), &external_only());
    assert_ne!(sound, twice);
    assert_eq!(unknown, twice);
    // At a login the monitors would have to be turned off.
    let [sound, twice, unknown] = planned(&login(), &desk_layout());
    assert_ne!(sound, twice);
    assert_eq!(unknown, sound);
}

#[test]
fn a_rollback_asks_for_no_size_the_server_counts_as_too_small() {
    // To the desk DP-2 fails, by when DP-1 has moved and the screen has grown.
    for from in [lid_closed(), external_only()] {
        let (state, screen) = at(&from);
        let mut server = counting_twice(&state, &screen, SizeCheck::CountsTwice);
        server.driver = Box::new(|_, config| config.crtc == C2 && config.x == 4480);
        let requests = Route::Direct
            .plan(&state, &screen, &desk_layout(), SizeCheck::CountsTwice)
            .unwrap();
        let result = Route::Direct.execute(&mut server, &state, &screen, &requests);
        assert_eq!(result, Err(failed_on("DP-2")));
        assert_eq!(server.refusals, []);
        assert_eq!((&server.state, server.screen), (&state, screen));
        // There and back: no more than once each way.
        for crtc in [C0, C1, C2] {
            let times = |list: &[u32]| list.iter().filter(|&&id| id == crtc).count();
            assert!(times(&server.configured) <= 2, "{crtc:#x}");
            assert!(times(&server.turned_off) <= 2, "{crtc:#x}");
        }
    }
}

/// A server that counts twice with the panel and DP-1, where DP-2 is to be added at the right
/// and always fails, and the requests for that. DP-1, unchanged, is counted to 6400, which the
/// new size of 7040 is enough for, but not the 4480 from before.
fn a_third_monitor_that_fails() -> (FakeServer, Vec<PlannedRequest>) {
    let (state, screen) = dual();
    let mut server = counting_twice(&state, &screen, SizeCheck::CountsTwice);
    server.driver = Box::new(|_, config| config.crtc == C2);
    let wanted = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 0))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ("DP-2", Some(settings(2560, 1440, 4480, 0))),
    ]);
    let requests = plan(&state, &screen, &wanted, SizeCheck::CountsTwice).unwrap();
    (server, requests)
}

#[test]
fn a_rollback_turns_off_only_what_is_in_the_way_of_the_size() {
    let (state, screen) = dual();
    let (mut server, requests) = a_third_monitor_that_fails();
    let result = Route::Direct.execute(&mut server, &state, &screen, &requests);
    assert_eq!(result, Err(failed_on("DP-2")));
    assert_eq!(server.refusals, []);
    assert_eq!((server.state, server.screen), (state, screen));
    assert_eq!(server.fewest_lit, 1);
    assert_eq!(server.turned_off, [C1]);
    assert_eq!(server.configured, [C1]);
}

#[test]
fn a_rollback_sets_back_before_the_size_what_fits_it_as_it_was() {
    // As before, but the panel moves down too: there it is counted to 1680, past the 1440 from
    // before, and at 0,0 it is not.
    let (state, screen) = dual();
    let mut server = counting_twice(&state, &screen, SizeCheck::CountsTwice);
    server.driver = Box::new(|_, config| config.crtc == C2);
    let wanted = layout(&[
        ("eDP-1", Some(settings(1920, 1080, 0, 300))),
        ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
        ("DP-2", Some(portrait(4960))),
    ]);
    let requests = plan(&state, &screen, &wanted, SizeCheck::CountsTwice).unwrap();
    let result = Route::Direct.execute(&mut server, &state, &screen, &requests);
    assert_eq!(result, Err(failed_on("DP-2")));
    assert_eq!(server.refusals, []);
    assert_eq!((server.state, server.screen), (state, screen));
    assert_eq!(server.fewest_lit, 1, "the panel stays lit");
    assert_eq!(server.turned_off, [C1]);
    assert_eq!(server.configured, [C0, C0, C1]);
}

#[test]
fn a_size_the_driver_refuses_in_such_a_rollback_is_set_with_every_output_off() {
    let (state, screen) = dual();
    let (mut server, requests) = a_third_monitor_that_fails();
    server.resizer = Box::new(|number, _| number == 1);
    let result = Route::Direct.execute(&mut server, &state, &screen, &requests);
    assert_eq!(result, Err(failed_on("DP-2")));
    assert_eq!(server.refusals.len(), 1);
    assert_eq!((server.state, server.screen), (state, screen));
}

#[test]
fn a_server_that_counts_the_transform_takes_an_output_scaled_below_1() {
    let (state, screen, wanted) = halved();
    let mut server = counting_twice(&state, &screen, SizeCheck::CountsTwice);
    let (result, routes) = apply(&mut server, &wanted);
    assert_eq!((result, routes), (Ok(()), vec![Route::Direct]));
    assert_eq!(server.turned_off, [C1], "the panel stays lit");
}
