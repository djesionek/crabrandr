//! Both routes against the scripted server of the executor tests, whose driver answers
//! `FAILED` to configures as a dock does.

use std::io;
use std::sync::{Arc, Mutex};

use crabrandr_core::backend::ApplyStep;
use crabrandr_core::model::ConnectorName;

use super::*;
use crate::exec::tests::{Driver, FakeServer, scenarios};
use crate::exec::{FAILED, SendError};
use crate::plan::tests::{
    C0, C1, DP1, DP2, M1080, ROTATE_0, dual, layout, light, primary, screen, settings, single,
    triple,
};
use crate::state::CrtcInfo;

/// Applies `layout` as the backend does; returns the result and the routes taken.
fn apply(server: &mut FakeServer, layout: &ResolvedLayout) -> (Result<(), ApplyError>, Vec<Route>) {
    let mut routes = Vec::new();
    let result = by_routes(|route| {
        routes.push(route);
        let (state, screen) = (server.state.clone(), server.screen);
        let requests = route.plan(&state, &screen, layout)?;
        route.execute(server, &state, &screen, &requests)
    });
    (result, routes)
}

fn shows(server: &FakeServer, layout: &ResolvedLayout) -> bool {
    plan(&server.state, &server.screen, layout) == Ok(vec![])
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
            Route::Gentle => Err(cannot.clone()),
        });
        assert_eq!(result, Err(failed_on("DP-1")));
    }
    // What the gentle route did to the screen is told as it is.
    let lost = ApplyError::Backend(BackendError::ConnectionLost("x".into()));
    let result = by_routes(|route| match route {
        Route::Direct => Err(failed_on("DP-1")),
        Route::Gentle => Err(lost.clone()),
    });
    assert_eq!(result, Err(lost));
}

#[test]
fn the_gentle_route_turns_off_what_changes_before_it_lights_anything() {
    for scenario in scenarios() {
        let Ok(requests) = plan_gently(&scenario.state, &scenario.screen, &scenario.layout) else {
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
        if scenario.route == Route::Direct {
            continue;
        }
        let (server, result) = scenario.run(|_| {});
        assert_eq!(result, Ok(()));
        // On the same CRTC before and after.
        let keeps = scenario.state.outputs.iter().any(|before| {
            before.crtc != 0
                && server
                    .state
                    .outputs
                    .iter()
                    .any(|after| after.id == before.id && after.crtc == before.crtc)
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
    assert!(kept >= 15, "only {kept} layouts keep an output");
}

#[test]
fn the_panel_is_the_output_kept_lit_when_every_output_changes() {
    let (state, screen) = dual();
    let requests = plan_gently(&state, &screen, &docked()).unwrap();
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
    let requests = plan_gently(&state, &screen, &changed).unwrap();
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
    let requests = plan_gently(&state, &landscape, &portrait).unwrap();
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
    let requests = plan(&state, &screen(3840, 1080), &docked()).unwrap();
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
        let requests = route.plan(&state, &screen, &alone)?;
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
    let requests = plan_gently(&state, &screen, &smaller).unwrap();
    let off: Vec<_> = requests
        .iter()
        .filter(|planned| planned.step == ApplyStep::Disable)
        .filter_map(|planned| planned.output.as_ref().map(ConnectorName::as_str))
        .collect();
    assert!(off.contains(&"DP-1"), "{off:?}");
    assert!(!off.contains(&"DP-2"), "{off:?}");
}
