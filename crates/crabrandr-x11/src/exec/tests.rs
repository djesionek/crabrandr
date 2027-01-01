//! Executor tests against a scripted connection: a model of the server that checks every
//! request the way RandR does and refuses, or loses the connection, at chosen requests.
//!
//! The plans come from [`plan`](crate::plan) on its own test fixtures; each is run with a
//! failure injected at every position, forward and while undoing.

use std::collections::{BTreeMap, BTreeSet};

use crabrandr_core::model::{OutputSettings, Reflection, ResolvedLayout, Rotation, Scale};

use super::*;
use crate::plan::plan;
use crate::plan::tests::{
    C1, C2, DP1, M1080, ONE, ROTATE_0, ROTATE_90, ROTATE_180, dual, dual_layout, footprint, layout,
    light, primary, rotated_scaled, screen, settings, single, triple,
};
use crate::route::Route;
use crate::state::{CrtcInfo, OutputInfo};

const INJECTED: &str = "injected refusal";
/// How the driver refuses a resize.
pub(crate) const RESIZE: &str = "BadMatch: the driver cannot resize";

/// A model of the server: applies what RandR would accept, refuses the rest, and refuses
/// or loses the connection at the request numbers it is told to.
pub(crate) struct FakeServer {
    pub(crate) state: RandrState,
    pub(crate) screen: ScreenInfo,
    /// Transforms and their filters sent and not yet put in effect, per CRTC.
    pending: BTreeMap<u32, ([i32; 9], Filter)>,
    /// Every request received, refused ones included.
    pub(crate) sent: Vec<Request>,
    /// Request numbers, from 0, to refuse.
    refuse: Vec<usize>,
    /// The request number at which the connection is lost.
    lose_at: Option<usize>,
    /// Whether the driver cannot carry out a configure that turns something on, asked with
    /// the state before it: answered `FAILED`.
    pub(crate) driver: Driver,
    /// The CRTCs changed while lit, in place, and not turned off since.
    pub(crate) moved: BTreeSet<u32>,
    /// Whether the driver refuses a resize, asked with the number of resizes it was asked
    /// for before and whether a moved CRTC is lit.
    pub(crate) resizer: Resizer,
    resizes: usize,
    /// The fewest connected outputs lit at any time.
    pub(crate) fewest_lit: usize,
    /// How it checks a screen size: as xorg-server 21.1 (`Sound`) or 26.1 (`CountsTwice`).
    pub(crate) checks: SizeCheck,
    /// What the sender knows of that.
    pub(crate) known: SizeCheck,
    /// Every request it found wrong and refused, the sizes its driver refused included.
    pub(crate) refusals: Vec<Request>,
    /// The CRTCs turned on or changed, one entry for each time.
    pub(crate) configured: Vec<u32>,
    /// The CRTCs turned off while lit, one entry for each time.
    pub(crate) turned_off: Vec<u32>,
}

pub(crate) type Driver = Box<dyn FnMut(&RandrState, &CrtcConfig) -> bool>;
pub(crate) type Resizer = Box<dyn FnMut(usize, bool) -> bool>;

impl FakeServer {
    pub(crate) fn new(state: &RandrState, screen: &ScreenInfo) -> Self {
        Self {
            state: state.clone(),
            screen: *screen,
            pending: BTreeMap::new(),
            sent: Vec::new(),
            refuse: Vec::new(),
            lose_at: None,
            driver: Box::new(|_, _| false),
            moved: BTreeSet::new(),
            resizer: Box::new(|_, _| false),
            resizes: 0,
            fewest_lit: usize::MAX,
            checks: SizeCheck::Sound,
            known: SizeCheck::Sound,
            refusals: Vec::new(),
            configured: Vec::new(),
            turned_off: Vec::new(),
        }
    }

    /// How many connected outputs are lit.
    pub(crate) fn lit(&self) -> usize {
        let lit = self.state.outputs.iter().filter(|output| {
            output.connection == 0
                && self
                    .state
                    .crtcs
                    .iter()
                    .any(|crtc| crtc.id == output.crtc && crtc.mode != 0)
        });
        lit.count()
    }

    fn crtc(&self, id: u32) -> Result<&CrtcInfo, String> {
        self.state
            .crtcs
            .iter()
            .find(|crtc| crtc.id == id)
            .ok_or_else(|| format!("BadCrtc {id:#x}"))
    }

    fn output(&self, id: u32) -> Result<&OutputInfo, String> {
        self.state
            .outputs
            .iter()
            .find(|output| output.id == id)
            .ok_or_else(|| format!("BadOutput {id:#x}"))
    }

    fn fits(crtc: &CrtcInfo, width: u16, height: u16) -> bool {
        crtc.mode == 0
            || (i32::from(crtc.x) + i32::from(crtc.width) <= i32::from(width)
                && i32::from(crtc.y) + i32::from(crtc.height) <= i32::from(height))
    }

    fn carry_out(&mut self, request: &Request) -> Result<(), String> {
        match request {
            Request::SetCrtcTransform {
                crtc,
                transform,
                filter,
            } => {
                if !self.crtc(*crtc)?.transforms {
                    return Err("BadValue: no transform support".into());
                }
                if filter.name.is_empty() && !filter.params.is_empty() {
                    return Err("BadMatch: parameters without a filter".into());
                }
                self.pending.insert(*crtc, (*transform, filter.clone()));
                Ok(())
            }
            Request::SetCrtcConfig(config) => self.configure(config),
            &Request::SetScreenSize {
                width,
                height,
                width_mm,
                height_mm,
            } => {
                let screen = self.screen;
                if !(screen.min_width..=screen.max_width).contains(&width)
                    || !(screen.min_height..=screen.max_height).contains(&height)
                    || width_mm == 0
                    || height_mm == 0
                {
                    return Err(format!("BadValue: screen {width}x{height}"));
                }
                if let Some(crtc) = self.state.crtcs.iter().find(|crtc| {
                    // The server measures in its own way, see `checks`; what the CRTC shows
                    // has to fit as well.
                    let (right, bottom) = if self.checks == SizeCheck::CountsTwice {
                        let mode = self.state.mode_size(crtc.mode).unwrap_or_default();
                        let at = (crtc.x, crtc.y);
                        let (right, bottom) =
                            counted_reach(mode, at, crtc.rotation, &crtc.transform);
                        (right.into(), bottom.into())
                    } else {
                        bare_reach(&self.state, crtc)
                    };
                    !Self::fits(crtc, width, height)
                        || (crtc.mode != 0
                            && (right > i32::from(width) || bottom > i32::from(height)))
                }) {
                    return Err(format!("BadMatch: CRTC {:#x} past the edge", crtc.id));
                }
                let number = self.resizes;
                self.resizes += 1;
                if (self.resizer)(number, !self.moved.is_empty()) {
                    return Err(RESIZE.into());
                }
                self.screen = ScreenInfo {
                    width,
                    height,
                    width_mm,
                    height_mm,
                    ..screen
                };
                Ok(())
            }
            &Request::SetOutputPrimary { output } => {
                if output != 0 {
                    self.output(output)?;
                }
                self.state.primary = output;
                Ok(())
            }
        }
    }

    /// `RRSetCrtcConfig`: puts a pending transform and its filter in effect, on or off.
    fn configure(&mut self, config: &CrtcConfig) -> Result<(), String> {
        let crtc = self.crtc(config.crtc)?.clone();
        let (transform, filter) = self
            .pending
            .get(&config.crtc)
            .cloned()
            .unwrap_or_else(|| (crtc.transform, Filter::of(&crtc)));
        let crtc = CrtcInfo {
            filter: filter.name,
            filter_params: filter.params,
            ..crtc
        };
        let lit = if config.mode == 0 {
            if !config.outputs.is_empty() {
                return Err("BadMatch: outputs without a mode".into());
            }
            CrtcInfo {
                x: config.x,
                y: config.y,
                width: 0,
                height: 0,
                mode: 0,
                rotation: config.rotation,
                transform,
                ..crtc
            }
        } else {
            if crtc.rotations & config.rotation != config.rotation {
                return Err("BadMatch: rotation not supported".into());
            }
            if config.outputs.is_empty() {
                return Err("BadMatch: a mode without outputs".into());
            }
            for &id in &config.outputs {
                let output = self.output(id)?;
                if !output.crtcs.contains(&config.crtc) {
                    return Err(format!("BadMatch: CRTC not possible for {id:#x}"));
                }
                if !output.modes.contains(&config.mode) {
                    return Err(format!("BadMatch: mode not offered by {id:#x}"));
                }
                if output.crtc != 0
                    && output.crtc != config.crtc
                    && self.crtc(output.crtc)?.mode != 0
                {
                    return Err(format!("BadMatch: output {id:#x} is on another CRTC"));
                }
                if config
                    .outputs
                    .iter()
                    .any(|&other| other != id && !output.clones.contains(&other))
                {
                    return Err("BadMatch: not clones".into());
                }
            }
            let (width, height) = footprint(&self.state, config.mode, config.rotation, &transform);
            let lit = CrtcInfo {
                x: config.x,
                y: config.y,
                width,
                height,
                mode: config.mode,
                rotation: config.rotation,
                transform,
                ..crtc
            };
            if !Self::fits(&lit, self.screen.width, self.screen.height) {
                return Err("BadValue: CRTC past the edge of the screen".into());
            }
            lit
        };
        self.pending.remove(&config.crtc);
        if config.mode != 0 {
            self.configured.push(config.crtc);
        } else if crtc.mode != 0 {
            self.turned_off.push(config.crtc);
        }
        if config.mode == 0 {
            self.moved.remove(&config.crtc);
        } else if crtc.mode != 0 {
            self.moved.insert(config.crtc);
        }
        *self
            .state
            .crtcs
            .iter_mut()
            .find(|info| info.id == config.crtc)
            .expect("checked above") = lit;
        for output in &mut self.state.outputs {
            if config.outputs.contains(&output.id) {
                output.crtc = config.crtc;
            } else if output.crtc == config.crtc {
                output.crtc = 0;
            }
        }
        Ok(())
    }

    /// Whether every pending transform is the one in effect with its filter, which the
    /// server takes for nothing pending.
    fn nothing_pending(&self) -> bool {
        self.pending.iter().all(|(&id, pending)| {
            self.crtc(id)
                .is_ok_and(|crtc| (crtc.transform, Filter::of(crtc)) == *pending)
        })
    }
}

impl Sender for FakeServer {
    fn send(&mut self, request: &Request) -> Result<(), SendError> {
        let number = self.sent.len();
        self.sent.push(request.clone());
        if self.lose_at == Some(number) {
            return Err(SendError::ConnectionLost("broken pipe".into()));
        }
        assert!(
            self.lose_at.is_none_or(|lost| number < lost),
            "sent after the connection was lost"
        );
        if self.refuse.contains(&number) {
            return Err(SendError::Refused(format!("{INJECTED} {number}")));
        }
        if let Request::SetCrtcConfig(config) = request
            && config.mode != 0
            && (self.driver)(&self.state, config)
        {
            return Err(SendError::Failed);
        }
        self.carry_out(request).map_err(|reason| {
            self.refusals.push(request.clone());
            SendError::Refused(reason)
        })?;
        self.fewest_lit = self.fewest_lit.min(self.lit());
        Ok(())
    }

    fn read_back(&mut self) -> Option<Shown> {
        Some(Shown {
            state: self.state.clone(),
            panning: Vec::new(),
        })
    }

    fn size_check(&self) -> SizeCheck {
        self.known
    }

    fn counts_twice(&mut self) {
        assert_eq!(self.known, SizeCheck::Unknown);
        self.known = SizeCheck::CountsTwice;
    }
}

/// A state, its screen and a layout to apply to it.
pub(crate) struct Scenario {
    pub(crate) name: String,
    pub(crate) state: RandrState,
    pub(crate) screen: ScreenInfo,
    pub(crate) layout: ResolvedLayout,
    pub(crate) route: Route,
    /// How the server checks a screen size, and is known to.
    pub(crate) server: SizeCheck,
}

impl Scenario {
    pub(crate) fn plan(&self) -> Vec<PlannedRequest> {
        self.route
            .plan(&self.state, &self.screen, &self.layout, self.server)
            .unwrap_or_else(|error| panic!("{}: {error}", self.name))
    }

    /// Runs the plan on a fresh server set up by `setup`.
    pub(crate) fn run(
        &self,
        setup: impl FnOnce(&mut FakeServer),
    ) -> (FakeServer, Result<(), ApplyError>) {
        let mut server = FakeServer::new(&self.state, &self.screen);
        (server.checks, server.known) = (self.server, self.server);
        setup(&mut server);
        let result = execute(&mut server, &self.state, &self.screen, &self.plan());
        (server, result)
    }
}

fn layouts() -> Vec<ResolvedLayout> {
    vec![
        layout(&[("eDP-1", Some(settings(1920, 1080, 0, 0)))]),
        dual_layout(),
        layout(&[
            ("eDP-1", Some(settings(1920, 1080, 0, 360))),
            ("DP-1", Some(primary(settings(2560, 1440, 1920, 0)))),
            ("DP-2", Some(settings(2560, 1440, 4480, 0))),
        ]),
        layout(&[
            (
                "eDP-1",
                Some(OutputSettings {
                    scale: Scale::uniform(1.5).unwrap(),
                    ..settings(1920, 1080, 0, 0)
                }),
            ),
            (
                "DP-1",
                Some(OutputSettings {
                    rotation: Rotation::Left,
                    reflection: Reflection::X,
                    ..settings(2560, 1440, 2880, 0)
                }),
            ),
        ]),
        layout(&[
            ("eDP-1", None),
            ("DP-1", Some(primary(settings(2560, 1440, 0, 0)))),
            (
                "DP-2",
                Some(OutputSettings {
                    rotation: Rotation::Right,
                    ..settings(2560, 1440, 2560, 0)
                }),
            ),
        ]),
    ]
}

/// The panel and DP-1 at 1920x1080 side by side, each on a CRTC that supports a rotation
/// the other one needs: the plan turns one off and swaps them.
fn crossed() -> (RandrState, ScreenInfo) {
    let (mut state, _) = single();
    light(
        &mut state,
        DP1,
        C1,
        M1080,
        (1920, 0),
        ROTATE_0,
        CrtcInfo::IDENTITY,
    );
    state.crtcs[0].rotations = ROTATE_0 | ROTATE_90;
    state.crtcs[1].rotations = ROTATE_0 | ROTATE_180;
    state.crtcs[2].rotations = ROTATE_0;
    (state, screen(3840, 1080))
}

fn crossed_layout(dp1_x: i32) -> ResolvedLayout {
    layout(&[
        (
            "eDP-1",
            Some(OutputSettings {
                rotation: Rotation::Inverted,
                ..settings(1920, 1080, 0, 0)
            }),
        ),
        (
            "DP-1",
            Some(OutputSettings {
                rotation: Rotation::Left,
                ..settings(1920, 1080, dp1_x, 0)
            }),
        ),
    ])
}

/// The rotated and scaled fixture with filters the plan never sends: the panel's scale
/// shown with `best`, DP-1 with a 3x1 `convolution` kernel. Undoing must restore them as
/// they were.
fn rotated_scaled_filtered() -> (RandrState, ScreenInfo) {
    let (mut state, screen) = rotated_scaled();
    state.crtcs[0].filter = b"best".to_vec();
    state.crtcs[1].filter = b"convolution".to_vec();
    state.crtcs[1].filter_params = vec![3 * ONE, ONE, ONE / 4, ONE / 2, ONE / 4];
    (state, screen)
}

/// Every fixture to every layout, and back from each layout to every fixture; the CRTC
/// swaps of the plan tests; a CRTC without transform support; filters the plan never
/// sends. Each on every route, on a server that checks a screen size either way.
pub(crate) fn scenarios() -> Vec<Scenario> {
    [SizeCheck::Sound, SizeCheck::CountsTwice]
        .into_iter()
        .flat_map(scenarios_on)
        .collect()
}

fn scenarios_on(server: SizeCheck) -> Vec<Scenario> {
    let mut fixtures: Vec<(&str, (RandrState, ScreenInfo))> = vec![
        ("single", single()),
        ("dual", dual()),
        ("triple", triple()),
        ("rotated and scaled", rotated_scaled()),
        (
            "rotated and scaled, unusual filters",
            rotated_scaled_filtered(),
        ),
    ];
    let (mut plain, plain_screen) = triple();
    plain.crtcs[2].transforms = false;
    fixtures.push(("triple, C2 without transforms", (plain, plain_screen)));

    let mut scenarios = Vec::new();
    for route in [Route::Direct, Route::Gentle, Route::Dark] {
        for (name, (state, screen)) in &fixtures {
            for (index, layout) in layouts().into_iter().enumerate() {
                scenarios.push(Scenario {
                    name: format!("{name} to layout {index}, {route}, {server:?}"),
                    state: state.clone(),
                    screen: *screen,
                    layout,
                    route,
                    server,
                });
            }
        }
        for (dp1_x, how) in [(2760, "grows"), (1920, "narrows")] {
            let (state, screen) = crossed();
            scenarios.push(Scenario {
                name: format!("crossed CRTCs, screen {how}, {route}, {server:?}"),
                state,
                screen,
                layout: crossed_layout(dp1_x),
                route,
                server,
            });
        }
    }
    scenarios
}

/// The scenarios whose plans have at least `min` requests; checks there are some.
fn with_requests(min: usize) -> Vec<Scenario> {
    let scenarios: Vec<Scenario> = scenarios()
        .into_iter()
        .filter(|scenario| scenario.plan().len() >= min)
        .collect();
    assert!(scenarios.len() >= 20, "too few plans to test");
    scenarios
}

/// The undo requests sent when request `failing` of the scenario's plan is refused.
fn undo_count(scenario: &Scenario, failing: usize) -> usize {
    let (server, _) = scenario.run(|server| server.refuse = vec![failing]);
    server.sent.len() - failing - 1
}

#[test]
fn every_plan_reaches_its_layout() {
    for scenario in scenarios() {
        let (server, result) = scenario.run(|_| {});
        assert_eq!(result, Ok(()), "{}", scenario.name);
        assert_eq!(
            server.sent.len(),
            scenario.plan().len(),
            "{}",
            scenario.name
        );
        assert_eq!(
            plan(
                &server.state,
                &server.screen,
                &scenario.layout,
                SizeCheck::Sound
            ),
            Ok(vec![]),
            "{}: planning again needs no request",
            scenario.name
        );
    }
}

#[test]
fn refusal_at_every_step_restores_the_previous_state() {
    let mut rolled_back = 0;
    for scenario in with_requests(1) {
        let requests = scenario.plan();
        for (failing, planned) in requests.iter().enumerate() {
            let what = format!("{}, request {failing} refused", scenario.name);
            let (server, result) = scenario.run(|server| server.refuse = vec![failing]);
            assert_eq!(
                result,
                Err(ApplyError::StepFailed {
                    output: planned.output.clone(),
                    step: planned.step,
                    reason: format!("{INJECTED} {failing}"),
                    retryable: false,
                }),
                "{what}"
            );
            let forward: Vec<&Request> = requests[..=failing].iter().map(|r| &r.request).collect();
            let sent: Vec<&Request> = server.sent[..=failing].iter().collect();
            assert_eq!(sent, forward, "{what}: the plan goes out in order");
            assert_eq!(server.state, scenario.state, "{what}: state restored");
            assert_eq!(server.screen, scenario.screen, "{what}: screen restored");
            assert!(server.nothing_pending(), "{what}: a transform left pending");
            assert_eq!(server.refusals, [], "{what}: refused by the server itself");
            if failing > 0 {
                assert!(server.sent.len() > failing + 1, "{what}: nothing undone");
                rolled_back += 1;
            }
        }
    }
    assert!(rolled_back >= 100, "only {rolled_back} rollbacks tested");
}

#[test]
fn refused_undo_at_every_position_reports_rollback_failure() {
    let mut cases = 0;
    let mut resizes = 0;
    for scenario in with_requests(2) {
        let requests = scenario.plan();
        for (failing, planned) in requests.iter().enumerate() {
            for undo in 0..undo_count(&scenario, failing) {
                let refused_undo = failing + 1 + undo;
                let what = format!("{}, request {failing} and undo {undo}", scenario.name);
                let (server, result) =
                    scenario.run(|server| server.refuse = vec![failing, refused_undo]);
                if matches!(server.sent[refused_undo], Request::SetScreenSize { .. }) {
                    // Undone another way.
                    assert!(
                        matches!(result, Err(ApplyError::StepFailed { .. })),
                        "{what}: {result:?}"
                    );
                    assert_eq!(server.state, scenario.state, "{what}: state restored");
                    assert_eq!(server.screen, scenario.screen, "{what}: screen restored");
                    assert!(server.nothing_pending(), "{what}: a transform left pending");
                    resizes += 1;
                    continue;
                }
                let Err(ApplyError::RollbackFailed {
                    output,
                    step,
                    reason,
                    rollback_reason,
                }) = result
                else {
                    panic!("{what}: {result:?}");
                };
                assert_eq!(
                    (output, step, reason),
                    (
                        planned.output.clone(),
                        planned.step,
                        format!("{INJECTED} {failing}")
                    ),
                    "{what}"
                );
                assert!(
                    rollback_reason.starts_with("undoing step '")
                        && rollback_reason.ends_with(&format!("{INJECTED} {refused_undo}")),
                    "{what}: {rollback_reason}"
                );
                // The other undos are sent all the same, in order; more may follow to light
                // an output. Where positions count twice, an output that could not be turned
                // off also keeps the size from being set, so the rest differs.
                if scenario.server == SizeCheck::Sound {
                    let (whole, _) = scenario.run(|server| server.refuse = vec![failing]);
                    assert!(
                        server.sent.starts_with(&whole.sent),
                        "{what}: undoing stopped"
                    );
                }
                assert!(server.lit() > 0, "{what}: dark");
                cases += 1;
            }
        }
    }
    assert!(cases >= 100, "only {cases} cases tested");
    assert!(resizes >= 20, "only {resizes} refused resizes tested");
}

#[test]
fn lost_connection_stops_at_once_and_keeps_the_refused_step() {
    for scenario in with_requests(1) {
        let requests = scenario.plan();
        for (failing, planned) in requests.iter().enumerate() {
            let what = format!("{}, lost at request {failing}", scenario.name);
            let (server, result) = scenario.run(|server| server.lose_at = Some(failing));
            assert_eq!(
                result,
                Err(ApplyError::Backend(BackendError::ConnectionLost(
                    "broken pipe".into()
                ))),
                "{what}"
            );
            assert_eq!(server.sent.len(), failing + 1, "{what}");

            for undo in 0..undo_count(&scenario, failing) {
                let lost = failing + 1 + undo;
                let (server, result) = scenario.run(|server| {
                    server.refuse = vec![failing];
                    server.lose_at = Some(lost);
                });
                let Err(ApplyError::RollbackFailed {
                    output,
                    step,
                    reason,
                    rollback_reason,
                }) = &result
                else {
                    panic!("{what}, undo {undo}: {result:?}");
                };
                assert_eq!(
                    (output, *step, reason),
                    (
                        &planned.output,
                        planned.step,
                        &format!("{INJECTED} {failing}")
                    ),
                    "{what}, undo {undo}: the refused step is kept"
                );
                assert!(
                    rollback_reason.ends_with("connection lost: broken pipe"),
                    "{what}, undo {undo}: {rollback_reason}"
                );
                assert_eq!(server.sent.len(), lost + 1, "{what}, undo {undo}");
            }
        }
    }
}

#[test]
fn undo_names_the_step_and_output_it_undoes() {
    // Single to dual: the screen grows, DP-1 is set up on C1, DP-1 becomes primary. The
    // primary request fails and undoing DP-1's configure is refused.
    let (state, screen) = single();
    let scenario = Scenario {
        name: "single to dual".into(),
        state,
        screen,
        layout: dual_layout(),
        route: Route::Direct,
        server: SizeCheck::Sound,
    };
    let requests = scenario.plan();
    assert_eq!(
        requests.iter().map(|r| r.step).collect::<Vec<_>>(),
        [
            ApplyStep::ScreenSize,
            ApplyStep::Scale,
            ApplyStep::Configure,
            ApplyStep::Primary
        ]
    );
    // The refused primary request changed nothing. Undo, in order: C1's transform and C1
    // off, for the configure; C1's transform, for the transform; the screen size. C1 was
    // never given a filter, so it gets none back.
    let (_, result) = scenario.run(|server| server.refuse = vec![3, 5]);
    assert_eq!(
        result,
        Err(ApplyError::RollbackFailed {
            output: Some(ConnectorName::new("DP-1")),
            step: ApplyStep::Primary,
            reason: format!("{INJECTED} 3"),
            rollback_reason: format!("undoing step 'disable': {INJECTED} 5"),
        })
    );
    let (server, _) = scenario.run(|server| server.refuse = vec![3]);
    let undo: Vec<&Request> = server.sent[4..].iter().collect();
    assert_eq!(
        undo,
        [
            &Request::SetCrtcTransform {
                crtc: C1,
                transform: CrtcInfo::IDENTITY,
                filter: Filter::default()
            },
            &Request::SetCrtcConfig(off(C1)),
            &Request::SetCrtcTransform {
                crtc: C1,
                transform: CrtcInfo::IDENTITY,
                filter: Filter::default()
            },
            &Request::SetScreenSize {
                width: 1920,
                height: 1080,
                width_mm: 480,
                height_mm: 270
            },
        ]
    );
}

#[test]
fn undoing_a_resize_with_unknown_physical_size_assumes_96_dpi() {
    let (state, mut screen) = single();
    screen.width_mm = 0;
    screen.height_mm = 0;
    let requests = plan(&state, &screen, &dual_layout(), SizeCheck::Sound).unwrap();
    let mut server = FakeServer::new(&state, &screen);
    server.refuse = vec![requests.len() - 1];
    let result = execute(&mut server, &state, &screen, &requests);
    assert!(
        matches!(result, Err(ApplyError::StepFailed { .. })),
        "{result:?}"
    );
    assert_eq!(server.state, state);
    // 1920 and 1080 pixels at 96 DPI.
    assert_eq!(
        server.sent.last(),
        Some(&Request::SetScreenSize {
            width: 1920,
            height: 1080,
            width_mm: 508,
            height_mm: 286
        })
    );
}

#[test]
fn transforms_get_their_filters_and_parameters_back_exactly() {
    // Unusual filters to dual: the panel's CRTC loses its scale of 1.5, DP-1's its
    // rotation; the plan sends `nearest` for both. The last request is refused.
    let (state, screen) = rotated_scaled_filtered();
    let requests = plan(&state, &screen, &dual_layout(), SizeCheck::Sound).unwrap();
    let mut server = FakeServer::new(&state, &screen);
    server.refuse = vec![requests.len() - 1];
    let result = execute(&mut server, &state, &screen, &requests);
    assert!(
        matches!(result, Err(ApplyError::StepFailed { .. })),
        "{result:?}"
    );
    assert_eq!(server.state, state);
    for crtc in &state.crtcs[..2] {
        assert!(
            server.sent.contains(&Request::SetCrtcTransform {
                crtc: crtc.id,
                transform: crtc.transform,
                filter: Filter::of(crtc),
            }),
            "{:#x} restored with {:?}",
            crtc.id,
            String::from_utf8_lossy(&crtc.filter)
        );
    }
}

#[test]
fn empty_plan_sends_nothing() {
    let (state, screen) = dual();
    let mut server = FakeServer::new(&state, &screen);
    assert_eq!(execute(&mut server, &state, &screen, &[]), Ok(()));
    assert!(server.sent.is_empty());
}

#[test]
fn plan_naming_an_unknown_crtc_is_refused_before_sending() {
    let (state, screen) = single();
    let mut requests = plan(&state, &screen, &dual_layout(), SizeCheck::Sound).unwrap();
    requests.push(PlannedRequest {
        step: ApplyStep::Disable,
        output: None,
        request: Request::SetCrtcConfig(off(C2 + 100)),
    });
    let mut server = FakeServer::new(&state, &screen);
    let result = execute(&mut server, &state, &screen, &requests);
    assert!(
        matches!(&result, Err(ApplyError::Backend(BackendError::Request(reason))) if reason.contains("CRTC")),
        "{result:?}"
    );
    assert!(server.sent.is_empty());
}
