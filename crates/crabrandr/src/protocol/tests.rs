use serde_json::{Value, json};

use super::*;

fn json_of<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

/// The request survives a round trip and serialises to exactly `expected`.
fn request_shape(request: Request, expected: Value) {
    assert_eq!(json_of(&request), expected);
    let line = expected.to_string();
    assert_eq!(parse_request(&line).unwrap(), request, "{line}");
}

fn layout() -> Layout {
    Layout::default()
}

#[test]
fn hello_request() {
    request_shape(
        Request {
            id: 1,
            call: Call::Hello(HelloParams {
                min_version: 1,
                max_version: 3,
            }),
        },
        json!({"id": 1, "method": "hello", "params": {"min_version": 1, "max_version": 3}}),
    );
}

fn parameterless() -> [(Call, &'static str); 6] {
    [
        (Call::Status(NoParams {}), "status"),
        (Call::Confirm(NoParams {}), "confirm"),
        (Call::Revert(NoParams {}), "revert"),
        (Call::Pause(NoParams {}), "pause"),
        (Call::Resume(NoParams {}), "resume"),
        (Call::Subscribe(NoParams {}), "subscribe"),
    ]
}

#[test]
fn parameterless_requests_have_an_empty_params_object() {
    for (call, method) in parameterless() {
        request_shape(
            Request { id: 7, call },
            json!({"id": 7, "method": method, "params": {}}),
        );
    }
}

#[test]
fn a_missing_params_is_read_as_empty() {
    for (call, method) in parameterless() {
        let line = json!({"id": 7, "method": method}).to_string();
        assert_eq!(
            parse_request(&line).unwrap(),
            Request { id: 7, call },
            "{method}"
        );
    }
}

#[test]
fn unknown_params_are_refused() {
    for (_, method) in parameterless() {
        let line = json!({"id": 3, "method": method, "params": {"force": true}}).to_string();
        let error = parse_error(&line);
        assert_eq!(
            (error.code, error.id),
            (ErrorCode::InvalidParams, Some(3)),
            "{method}"
        );
    }
    let target = json!({"kind": "profile", "name": "p"});
    for (method, params) in [
        (
            "hello",
            json!({"min_version": 1, "max_version": 1, "extra": 1}),
        ),
        (
            "apply",
            json!({"target": target, "save": false, "force": true}),
        ),
        (
            "trial_apply",
            json!({"target": target, "timeout_secs": 5, "force": true}),
        ),
        (
            "apply",
            json!({"target": {"kind": "profile", "name": "p", "force": true}}),
        ),
        (
            "apply",
            json!({"target": {"kind": "preset", "name": "p", "force": true}}),
        ),
    ] {
        let line = json!({"id": 4, "method": method, "params": params}).to_string();
        let error = parse_error(&line);
        assert_eq!(
            (error.code, error.id),
            (ErrorCode::InvalidParams, Some(4)),
            "{line}"
        );
    }
}

#[test]
fn unknown_request_fields_are_refused_and_params_must_be_an_object() {
    let error = parse_error(r#"{"id": 1, "method": "status", "force": true}"#);
    assert_eq!((error.code, error.id), (ErrorCode::InvalidParams, Some(1)));
    let error = parse_error(r#"{"id": 1, "method": "status", "params": [1]}"#);
    assert_eq!((error.code, error.id), (ErrorCode::InvalidParams, Some(1)));
    let error = parse_error(r#"{"id": 1, "method": "status", "params": null}"#);
    assert_eq!((error.code, error.id), (ErrorCode::InvalidParams, Some(1)));
}

#[test]
fn apply_request_for_each_target() {
    request_shape(
        Request {
            id: 2,
            call: Call::Apply(ApplyParams {
                target: Target::Profile {
                    name: "desk".into(),
                },
                save: true,
            }),
        },
        json!({"id": 2, "method": "apply",
               "params": {"target": {"kind": "profile", "name": "desk"}, "save": true}}),
    );
    request_shape(
        Request {
            id: 3,
            call: Call::Apply(ApplyParams {
                target: Target::Preset {
                    name: "mirror".into(),
                },
                save: false,
            }),
        },
        json!({"id": 3, "method": "apply",
               "params": {"target": {"kind": "preset", "name": "mirror"}, "save": false}}),
    );
    let call = Call::Apply(ApplyParams {
        target: Target::Layout { layout: layout() },
        save: false,
    });
    let line = json_of(&Request {
        id: 4,
        call: call.clone(),
    })
    .to_string();
    assert_eq!(parse_request(&line).unwrap(), Request { id: 4, call });
}

#[test]
fn apply_save_defaults_to_false() {
    let line = json!({"id": 5, "method": "apply",
                      "params": {"target": {"kind": "profile", "name": "p"}}})
    .to_string();
    let Call::Apply(params) = parse_request(&line).unwrap().call else {
        panic!("not an apply");
    };
    assert!(!params.save);
}

#[test]
fn trial_apply_request() {
    request_shape(
        Request {
            id: 6,
            call: Call::TrialApply(TrialApplyParams {
                target: Target::Profile { name: "p".into() },
                timeout_secs: 15,
                expect: None,
            }),
        },
        json!({"id": 6, "method": "trial_apply",
               "params": {"target": {"kind": "profile", "name": "p"}, "timeout_secs": 15}}),
    );
}

#[test]
fn trial_apply_request_with_the_monitors_expected() {
    request_shape(
        Request {
            id: 6,
            call: Call::TrialApply(TrialApplyParams {
                target: Target::Profile { name: "p".into() },
                timeout_secs: 15,
                expect: Some(vec![ExpectedMonitor {
                    monitor: MonitorId::Internal,
                    connector: ConnectorName::new("eDP-1"),
                }]),
            }),
        },
        json!({"id": 6, "method": "trial_apply",
               "params": {"target": {"kind": "profile", "name": "p"}, "timeout_secs": 15,
                          "expect": [{"monitor": "internal", "connector": "eDP-1"}]}}),
    );
    // A field unknown inside `expect` is refused, as everywhere in `params`.
    let line = json!({"id": 6, "method": "trial_apply",
        "params": {"target": {"kind": "profile", "name": "p"}, "timeout_secs": 15,
                   "expect": [{"monitor": "internal", "connector": "eDP-1", "x": 1}]}})
    .to_string();
    assert!(parse_request(&line).is_err());
}

#[test]
fn every_method_name_is_listed() {
    let calls = [
        Call::Hello(HelloParams::current()),
        Call::Status(NoParams {}),
        Call::Apply(ApplyParams {
            target: Target::Profile { name: "p".into() },
            save: false,
        }),
        Call::TrialApply(TrialApplyParams {
            target: Target::Profile { name: "p".into() },
            timeout_secs: 1,
            expect: None,
        }),
        Call::Confirm(NoParams {}),
        Call::Revert(NoParams {}),
        Call::Pause(NoParams {}),
        Call::Resume(NoParams {}),
        Call::Subscribe(NoParams {}),
    ];
    let names: Vec<String> = calls
        .into_iter()
        .map(|call| {
            let v = json_of(&Request { id: 1, call });
            v["method"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(names, METHODS);
}

#[test]
fn ok_response_shapes() {
    let cases = [
        (
            Response::ok(
                1,
                &HelloResult {
                    version: 1,
                    daemon: "0.0.0".into(),
                    apply_bound_ms: None,
                },
            ),
            json!({"id": 1, "result": {"version": 1, "daemon": "0.0.0"}}),
        ),
        (
            Response::ok(
                1,
                &HelloResult {
                    version: 1,
                    daemon: "0.0.0".into(),
                    apply_bound_ms: Some(65_000),
                },
            ),
            json!({"id": 1, "result":
                {"version": 1, "daemon": "0.0.0", "apply_bound_ms": 65000}}),
        ),
        (
            Response::ok(
                2,
                &StatusResult {
                    setup: Some(SetupStatus {
                        fingerprint: "ab".into(),
                        profile: None,
                        connectors: vec!["DP-1".into()],
                    }),
                    paused: false,
                    paused_since: None,
                    trial: true,
                    revert_pending: true,
                    revert_failed: None,
                    revert_asked: false,
                },
            ),
            json!({"id": 2, "result": {
                "setup": {"fingerprint": "ab", "profile": null, "connectors": ["DP-1"]},
                "paused": false, "trial": true, "revert_pending": true}}),
        ),
        (
            Response::ok(
                3,
                &StatusResult {
                    setup: None,
                    paused: true,
                    paused_since: Some(1_700_000_000),
                    trial: false,
                    revert_pending: false,
                    revert_failed: None,
                    revert_asked: false,
                },
            ),
            json!({"id": 3, "result": {"setup": null, "paused": true, "paused_since": 1_700_000_000, "trial": false}}),
        ),
        (
            Response::ok(
                5,
                &StatusResult {
                    setup: None,
                    paused: false,
                    paused_since: None,
                    trial: false,
                    revert_pending: false,
                    revert_failed: Some("its record is gone".into()),
                    revert_asked: false,
                },
            ),
            json!({"id": 5, "result": {"setup": null, "paused": false, "trial": false,
                "revert_failed": "its record is gone"}}),
        ),
        (
            Response::ok(
                4,
                &ApplyResult {
                    saved: true,
                    ..ApplyResult::default()
                },
            ),
            json!({"id": 4, "result": {"saved": true}}),
        ),
        (
            Response::ok(
                5,
                &TrialApplyResult {
                    timeout_secs: 15,
                    panel_modes: Vec::new(),
                },
            ),
            json!({"id": 5, "result": {"timeout_secs": 15}}),
        ),
        (
            Response::ok(
                5,
                &TrialApplyResult {
                    timeout_secs: 15,
                    panel_modes: vec!["eDP-1: replaced".into()],
                },
            ),
            json!({"id": 5, "result": {"timeout_secs": 15, "panel_modes": ["eDP-1: replaced"]}}),
        ),
        (Response::ok(6, &Empty {}), json!({"id": 6, "result": {}})),
        (
            Response::ok(
                7,
                &ApplyResult {
                    saved: true,
                    profile: Some("desk".into()),
                    save: Some(SaveKind::Replaced),
                    fingerprint: Some("ab".into()),
                    warnings: vec!["record left".into()],
                },
            ),
            json!({"id": 7, "result": {"saved": true, "profile": "desk", "save": "replaced",
                "fingerprint": "ab", "warnings": ["record left"]}}),
        ),
        (
            Response::ok(8, &RevertResult::default()),
            json!({"id": 8, "result": {}}),
        ),
        (
            Response::ok(
                9,
                &RevertResult {
                    warnings: vec!["record left".into()],
                },
            ),
            json!({"id": 9, "result": {"warnings": ["record left"]}}),
        ),
    ];
    for (response, expected) in cases {
        assert_eq!(json_of(&response), expected);
        assert_eq!(
            serde_json::from_value::<Response>(expected).unwrap(),
            response
        );
    }
}

#[test]
fn error_response_shapes() {
    let response = Response::error(Some(9), ErrorCode::UnsupportedVersion, "no");
    let expected = json!({"id": 9, "error": {"code": "unsupported_version", "message": "no"}});
    assert_eq!(json_of(&response), expected);
    assert_eq!(
        serde_json::from_value::<Response>(expected).unwrap(),
        response
    );

    let response = Response::error(None, ErrorCode::BadRequest, "x");
    let expected = json!({"id": null, "error": {"code": "bad_request", "message": "x"}});
    assert_eq!(json_of(&response), expected);
    assert_eq!(
        serde_json::from_value::<Response>(expected).unwrap(),
        response
    );
}

#[test]
fn error_codes_have_stable_names() {
    use ErrorCode::*;
    let names = [
        (BadRequest, "bad_request"),
        (LineTooLong, "line_too_long"),
        (UnknownMethod, "unknown_method"),
        (InvalidParams, "invalid_params"),
        (UnsupportedVersion, "unsupported_version"),
        (HelloRequired, "hello_required"),
        (NotImplemented, "not_implemented"),
        (InvalidState, "invalid_state"),
        (ApplyFailed, "apply_failed"),
        (TooManyConnections, "too_many_connections"),
        (SetupChanged, "setup_changed"),
        (Internal, "internal"),
        (Unknown, "unknown"),
    ];
    for (code, name) in names {
        assert_eq!(json_of(&code), name);
    }
}

#[test]
fn an_unknown_actor_is_read_as_unknown() {
    let event: Event =
        serde_json::from_value(json!({"event": "applied", "by": "someone", "profile": null}))
            .unwrap();
    assert_eq!(
        event,
        Event::Applied {
            by: Actor::Unknown,
            profile: None
        }
    );
}

#[test]
fn event_shapes() {
    let setup = SetupStatus {
        fingerprint: "ab".into(),
        profile: Some("desk".into()),
        connectors: vec!["DP-1".into(), "eDP-1".into()],
    };
    let cases = [
        (
            Event::SetupChanged { setup },
            json!({"event": "setup_changed", "setup": {
                "fingerprint": "ab", "profile": "desk", "connectors": ["DP-1", "eDP-1"]}}),
        ),
        (
            Event::Applied {
                by: Actor::Daemon,
                profile: Some("desk".into()),
            },
            json!({"event": "applied", "by": "daemon", "profile": "desk"}),
        ),
        (
            Event::Applied {
                by: Actor::Client,
                profile: None,
            },
            json!({"event": "applied", "by": "client", "profile": null}),
        ),
        (
            Event::ApplyFailed {
                message: "rejected".into(),
                failure: ApplyFailure {
                    output: Some("DP-1".into()),
                    step: Some("set_crtc".into()),
                    rollback: Rollback::Succeeded,
                },
            },
            json!({"event": "apply_failed", "message": "rejected", "output": "DP-1",
                   "step": "set_crtc", "rollback": "succeeded"}),
        ),
        (
            Event::ApplyFailed {
                message: "no".into(),
                failure: ApplyFailure {
                    output: None,
                    step: None,
                    rollback: Rollback::NotNeeded,
                },
            },
            json!({"event": "apply_failed", "message": "no", "output": null,
                   "step": null, "rollback": "not_needed"}),
        ),
        (
            Event::TrialStarted { timeout_secs: 15 },
            json!({"event": "trial_started", "timeout_secs": 15}),
        ),
        (
            Event::trial_ended(TrialOutcome::TimedOut),
            json!({"event": "trial_ended", "outcome": "timed_out"}),
        ),
        (
            Event::trial_ended(TrialOutcome::Confirmed),
            json!({"event": "trial_ended", "outcome": "confirmed"}),
        ),
        (
            Event::trial_ended(TrialOutcome::Reverted),
            json!({"event": "trial_ended", "outcome": "reverted"}),
        ),
        (
            Event::TrialEnded {
                outcome: TrialOutcome::RevertFailed,
                message: Some("its record is gone".into()),
            },
            json!({"event": "trial_ended", "outcome": "revert_failed",
                "message": "its record is gone"}),
        ),
        (Event::Paused, json!({"event": "paused"})),
        (Event::Resumed, json!({"event": "resumed"})),
    ];
    for (event, expected) in cases {
        assert_eq!(json_of(&event), expected);
        assert_eq!(serde_json::from_value::<Event>(expected).unwrap(), event);
    }
}

fn parse_error(line: &str) -> ParseError {
    parse_request(line).unwrap_err()
}

#[test]
fn malformed_lines_are_bad_requests() {
    for line in [
        "",
        "not json",
        "[1]",
        "42",
        "{}",
        r#"{"id": -1, "method": "status"}"#,
    ] {
        let error = parse_error(line);
        assert_eq!(error.code, ErrorCode::BadRequest, "{line}");
        assert_eq!(error.id, None, "{line}");
    }
    let error = parse_error(r#"{"id": 3}"#);
    assert_eq!((error.code, error.id), (ErrorCode::BadRequest, Some(3)));
}

#[test]
fn unknown_method_keeps_the_id() {
    let error = parse_error(r#"{"id": 4, "method": "reboot"}"#);
    assert_eq!((error.code, error.id), (ErrorCode::UnknownMethod, Some(4)));
}

#[test]
fn bad_params_keep_the_id() {
    for line in [
        r#"{"id": 5, "method": "hello"}"#,
        r#"{"id": 5, "method": "hello", "params": {"min_version": "one", "max_version": 1}}"#,
        r#"{"id": 5, "method": "apply", "params": {"target": {"kind": "nowhere"}}}"#,
        r#"{"id": 5, "method": "trial_apply", "params": {"target": {"kind": "profile", "name": "p"}}}"#,
    ] {
        let error = parse_error(line);
        assert_eq!(
            (error.code, error.id),
            (ErrorCode::InvalidParams, Some(5)),
            "{line}"
        );
    }
}

#[test]
fn rollback_states_have_stable_names() {
    for (rollback, name) in [
        (Rollback::NotNeeded, "not_needed"),
        (Rollback::Succeeded, "succeeded"),
        (Rollback::Failed, "failed"),
        (Rollback::Unknown, "unknown"),
    ] {
        assert_eq!(json_of(&rollback), name);
    }
}

#[test]
fn unknown_error_codes_and_event_types_do_not_fail_to_parse() {
    let answer: Response = serde_json::from_value(json!({
        "id": 1,
        "error": {"code": "from_the_future", "message": "m", "data": {"x": 1}, "more": true}
    }))
    .unwrap();
    let Response::Err { error, .. } = answer else {
        panic!("not an error");
    };
    assert_eq!(error.code, ErrorCode::Unknown);
    assert_eq!(error.message, "m");

    let event: Event =
        serde_json::from_value(json!({"event": "from_the_future", "anything": [1, 2]})).unwrap();
    assert_eq!(event, Event::Unknown);
    // Known events ignore fields they do not know.
    let event: Event =
        serde_json::from_value(json!({"event": "paused", "since": "yesterday"})).unwrap();
    assert_eq!(event, Event::Paused);
}

#[test]
fn results_ignore_fields_they_do_not_know() {
    let result: StatusResult = serde_json::from_value(
        json!({"setup": null, "paused": false, "trial": false, "uptime": 3}),
    )
    .unwrap();
    assert!(!result.paused);
    // Absent unless true.
    assert!(!result.revert_pending);
    let result: HelloResult =
        serde_json::from_value(json!({"version": 1, "daemon": "9", "features": []})).unwrap();
    assert_eq!(result.version, 1);
}

#[test]
fn versions_are_negotiated_to_the_highest_common_one() {
    let daemon = SupportedVersions { min: 2, max: 4 };
    let client = |min_version, max_version| HelloParams {
        min_version,
        max_version,
    };
    assert_eq!(daemon.negotiate(&client(1, 3)), Some(3));
    assert_eq!(daemon.negotiate(&client(3, 9)), Some(4));
    assert_eq!(daemon.negotiate(&client(4, 4)), Some(4));
    assert_eq!(daemon.negotiate(&client(2, 2)), Some(2));
    assert_eq!(daemon.negotiate(&client(5, 9)), None);
    assert_eq!(daemon.negotiate(&client(0, 1)), None);
    assert_eq!(
        SupportedVersions::CURRENT.negotiate(&HelloParams::current()),
        Some(PROTOCOL_VERSION)
    );
}

#[test]
fn unsupported_version_carries_the_range() {
    let response = Response::error_with(
        Some(1),
        ErrorCode::UnsupportedVersion,
        "no",
        &SupportedVersions { min: 1, max: 2 },
    );
    assert_eq!(
        json_of(&response),
        json!({"id": 1, "error": {"code": "unsupported_version", "message": "no",
                                   "data": {"min": 1, "max": 2}}})
    );
    let Response::Err { error, .. } = response else {
        panic!("not an error");
    };
    assert_eq!(
        error.supported_versions(),
        Some(SupportedVersions { min: 1, max: 2 })
    );
    assert_eq!(error.apply_failure(), None);
}

#[test]
fn apply_failed_carries_the_failure() {
    let failure = ApplyFailure {
        output: Some("HDMI-1".into()),
        step: Some("set_crtc".into()),
        rollback: Rollback::Failed,
    };
    let response = Response::error_with(Some(2), ErrorCode::ApplyFailed, "boom", &failure);
    assert_eq!(
        json_of(&response),
        json!({"id": 2, "error": {"code": "apply_failed", "message": "boom",
                                   "data": {"output": "HDMI-1", "step": "set_crtc",
                                            "rollback": "failed"}}})
    );
    let Response::Err { error, .. } = response else {
        panic!("not an error");
    };
    assert_eq!(error.apply_failure(), Some(failure));
}

#[test]
fn params_that_is_not_an_object_is_refused_even_when_a_struct_would_take_it() {
    for params in ["[]", "[1]", r#""x""#, "5", "true", "null"] {
        for method in ["status", "pause", "subscribe", "hello", "apply"] {
            let line = format!(r#"{{"id": 6, "method": "{method}", "params": {params}}}"#);
            let error = parse_error(&line);
            assert_eq!(
                (error.code, error.id),
                (ErrorCode::InvalidParams, Some(6)),
                "{line}"
            );
        }
    }
}

#[test]
fn a_duplicate_key_is_refused_wherever_it_is() {
    for line in [
        r#"{"id": 1, "id": 2, "method": "status"}"#,
        r#"{"id": 1, "method": "status", "method": "pause"}"#,
        r#"{"id": 1, "method": "status", "params": {}, "params": {}}"#,
        r#"{"id": 1, "method": "hello", "params": {"min_version": 1, "min_version": 2, "max_version": 3}}"#,
        r#"{"id": 1, "method": "apply", "params": {"target": {"kind": "profile", "name": "a", "name": "b"}}}"#,
        r#"{"id": 1, "method": "reboot", "params": {"a": [{"b": 1, "b": 2}]}}"#,
    ] {
        let error = parse_error(line);
        assert_eq!(error.code, ErrorCode::BadRequest, "{line}");
        assert!(
            error.message.contains("duplicate key"),
            "{line}: {}",
            error.message
        );
    }
    // The same key in different objects is fine.
    let line = r#"{"id": 1, "method": "apply", "params": {"target": {"kind": "profile", "name": "a"}, "save": true}}"#;
    parse_request(line).unwrap();
}

#[test]
fn an_outcome_this_build_does_not_know_is_read_as_unknown() {
    let event: Event = serde_json::from_value(
        json!({"event": "trial_ended", "outcome": "from_the_future", "message": "m"}),
    )
    .unwrap();
    assert_eq!(
        event,
        Event::TrialEnded {
            outcome: TrialOutcome::Unknown,
            message: Some("m".into()),
        }
    );
}

#[test]
fn a_client_survives_an_outcome_it_does_not_know() {
    use std::io::{BufRead, BufReader, Write};

    let dir = crate::testutil::TempDir::new();
    let listener = std::os::unix::net::UnixListener::bind(dir.socket()).unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let unknown = r#"{"event":"trial_ended","outcome":"from_the_future"}"#;
        for answer in [r#"{"id":1,"result":{}}"#, r#"{"id":2,"result":{}}"#] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            // The event arrives while the client waits for its answer.
            writeln!(writer, "{unknown}\n{answer}").unwrap();
        }
    });
    let mut client = crate::client::Client::connect(&dir.socket())
        .unwrap()
        .unwrap();
    client.subscribe().unwrap();
    client.resume().unwrap();
    for _ in 0..2 {
        assert_eq!(
            client.next_event().unwrap(),
            Event::trial_ended(TrialOutcome::Unknown)
        );
    }
    server.join().unwrap();
}

/// A daemon older than `panel_modes` does not send it, and a result may hold fields this
/// build does not know (compatibility rules 3 and 4).
#[test]
fn a_trial_result_is_read_with_and_without_the_fields_known() {
    let old: TrialApplyResult = serde_json::from_value(json!({"timeout_secs": 15})).unwrap();
    assert_eq!(old.panel_modes, Vec::<String>::new());
    let newer: TrialApplyResult =
        serde_json::from_value(json!({"timeout_secs": 15, "added_later": 1})).unwrap();
    assert_eq!(newer.timeout_secs, 15);
}
