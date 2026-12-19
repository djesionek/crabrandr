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
            call: Call::Hello(HelloParams { version: 1 }),
        },
        json!({"id": 1, "method": "hello", "params": {"version": 1}}),
    );
}

#[test]
fn parameterless_requests() {
    for (call, method) in [
        (Call::Status, "status"),
        (Call::Confirm, "confirm"),
        (Call::Revert, "revert"),
        (Call::Pause, "pause"),
        (Call::Resume, "resume"),
        (Call::Subscribe, "subscribe"),
    ] {
        let request = Request { id: 7, call };
        // The canonical form has no `params`; a missing one is read the same.
        let line = json!({"id": 7, "method": method}).to_string();
        assert_eq!(parse_request(&line).unwrap(), request, "{method}");
        let canonical = json_of(&request);
        assert_eq!(canonical["method"], method);
        assert_eq!(parse_request(&canonical.to_string()).unwrap(), request);
    }
}

#[test]
fn parameterless_requests_accept_empty_params() {
    for method in [
        "status",
        "confirm",
        "revert",
        "pause",
        "resume",
        "subscribe",
    ] {
        let line = json!({"id": 2, "method": method, "params": {}}).to_string();
        let request = parse_request(&line).unwrap_or_else(|e| panic!("{method}: {e:?}"));
        assert_eq!(request.id, 2);
    }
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
            }),
        },
        json!({"id": 6, "method": "trial_apply",
               "params": {"target": {"kind": "profile", "name": "p"}, "timeout_secs": 15}}),
    );
}

#[test]
fn every_method_name_is_listed() {
    let calls = [
        Call::Hello(HelloParams { version: 1 }),
        Call::Status,
        Call::Apply(ApplyParams {
            target: Target::Profile { name: "p".into() },
            save: false,
        }),
        Call::TrialApply(TrialApplyParams {
            target: Target::Profile { name: "p".into() },
            timeout_secs: 1,
        }),
        Call::Confirm,
        Call::Revert,
        Call::Pause,
        Call::Resume,
        Call::Subscribe,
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
                },
            ),
            json!({"id": 1, "result": {"version": 1, "daemon": "0.0.0"}}),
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
                    trial: true,
                },
            ),
            json!({"id": 2, "result": {
                "setup": {"fingerprint": "ab", "profile": null, "connectors": ["DP-1"]},
                "paused": false, "trial": true}}),
        ),
        (
            Response::ok(
                3,
                &StatusResult {
                    setup: None,
                    paused: true,
                    trial: false,
                },
            ),
            json!({"id": 3, "result": {"setup": null, "paused": true, "trial": false}}),
        ),
        (
            Response::ok(4, &ApplyResult { saved: true }),
            json!({"id": 4, "result": {"saved": true}}),
        ),
        (
            Response::ok(5, &TrialApplyResult { timeout_secs: 15 }),
            json!({"id": 5, "result": {"timeout_secs": 15}}),
        ),
        (Response::ok(6, &Empty {}), json!({"id": 6, "result": {}})),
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
        (Internal, "internal"),
    ];
    for (code, name) in names {
        assert_eq!(json_of(&code), name);
    }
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
                by: Actor::External,
                profile: None,
            },
            json!({"event": "applied", "by": "external", "profile": null}),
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
                output: Some("DP-1".into()),
                step: Some("set_crtc".into()),
                message: "rejected".into(),
            },
            json!({"event": "apply_failed", "output": "DP-1", "step": "set_crtc",
                   "message": "rejected"}),
        ),
        (
            Event::TrialStarted { timeout_secs: 15 },
            json!({"event": "trial_started", "timeout_secs": 15}),
        ),
        (
            Event::TrialEnded {
                outcome: TrialOutcome::TimedOut,
            },
            json!({"event": "trial_ended", "outcome": "timed_out"}),
        ),
        (
            Event::TrialEnded {
                outcome: TrialOutcome::Confirmed,
            },
            json!({"event": "trial_ended", "outcome": "confirmed"}),
        ),
        (
            Event::TrialEnded {
                outcome: TrialOutcome::Reverted,
            },
            json!({"event": "trial_ended", "outcome": "reverted"}),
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
        r#"{"id": 5, "method": "hello", "params": {"version": "one"}}"#,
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
