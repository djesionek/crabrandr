//! `crabrandr debug dump`: writes the complete RandR state to one JSON file, for bug
//! reports and test fixtures (SPEC §4.8).

use std::io::Write as _;

use crabrandr_x11::state::{RandrState, ScreenInfo};
use crabrandr_x11::{X11Backend, dump};

use crate::cli::DumpArgs;

/// The text of the dump of `state` on `screen`.
pub fn render(state: &RandrState, screen: ScreenInfo, redact: bool) -> String {
    if redact {
        dump::to_json(&dump::redact(state), screen, true)
    } else {
        dump::to_json(state, screen, false)
    }
}

/// Writes `text` to a new file `path`; fails if it exists.
pub fn write_new(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// Writes `text` to the new file `path`, or to `stdout` when there is none.
pub fn write_output(
    path: Option<&std::path::Path>,
    text: &str,
    stdout: &mut impl std::io::Write,
) -> Result<(), String> {
    match path {
        None => stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|error| format!("cannot write to standard output: {error}")),
        Some(path) => write_new(path, text)
            .map_err(|error| format!("cannot write {}: {error}", path.display())),
    }
}

/// Runs the command.
pub fn run(args: &DumpArgs) -> Result<(), String> {
    let redact = !args.no_redact;
    // `None` for standard output.
    let output = (args.output.as_os_str() != "-").then_some(args.output.as_path());
    let backend = X11Backend::connect(None).map_err(|error| error.to_string())?;
    let state = backend
        .read_raw_state()
        .map_err(|error| error.to_string())?;
    let screen = backend
        .read_screen_info()
        .map_err(|error| error.to_string())?;
    let text = render(&state, screen, redact);
    write_output(output, &text, &mut std::io::stdout())?;
    if let Some(path) = output {
        eprintln!("wrote {}", path.display());
    }
    if !redact {
        eprintln!("warning: the dump is not redacted and contains monitor serial numbers");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser as _;
    use crabrandr_x11::state::{OutputInfo, Property};

    use super::*;
    use crate::cli::{Cli, Command, DebugCommand};

    fn state_with_serial() -> RandrState {
        let mut edid = vec![0u8; 256];
        edid[12..16].copy_from_slice(&0xcafe_f00d_u32.to_le_bytes());
        RandrState {
            outputs: vec![OutputInfo {
                name: b"DP-1".to_vec(),
                edid: Some(Property {
                    type_atom: 19,
                    format: 8,
                    data: edid,
                }),
                ..OutputInfo::default()
            }],
            ..RandrState::default()
        }
    }

    /// The arguments of `crabrandr debug dump <args>`.
    fn parse(args: &[&str]) -> Result<DumpArgs, clap::Error> {
        let line = ["crabrandr", "debug", "dump"].iter().chain(args);
        match Cli::try_parse_from(line)?.command {
            Command::Debug(debug) => {
                let DebugCommand::Dump(args) = debug.command;
                Ok(args)
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn redaction_is_the_default() {
        let args = parse(&[]).unwrap();
        assert!(!args.no_redact);
        assert_eq!(args.output, PathBuf::from("crabrandr-dump.json"));
        assert!(parse(&["--no-redact"]).unwrap().no_redact);
    }

    #[test]
    fn output_can_be_a_file_or_stdout() {
        for flag in ["-o", "--output"] {
            assert_eq!(
                parse(&[flag, "a.json"]).unwrap().output,
                PathBuf::from("a.json")
            );
            assert_eq!(parse(&[flag, "-"]).unwrap().output, PathBuf::from("-"));
        }
    }

    #[test]
    fn rendered_dump_is_redacted_unless_asked_otherwise() {
        let state = state_with_serial();
        let serial_hex = "0df0feca";
        assert!(render(&state, ScreenInfo::default(), false).contains(serial_hex));
        let redacted = render(&state, ScreenInfo::default(), true);
        assert!(!redacted.contains(serial_hex));
        assert!(dump::parse(&redacted).unwrap().redacted);
    }

    #[test]
    fn stdout_output_is_the_parsable_dump_and_creates_no_file() {
        let text = render(&state_with_serial(), ScreenInfo::default(), true);
        let mut out = Vec::new();
        write_output(None, &text, &mut out).unwrap();
        let written = String::from_utf8(out).unwrap();
        assert_eq!(written, text);
        assert_eq!(dump::parse(&written).unwrap().state.outputs.len(), 1);
    }

    #[test]
    fn an_existing_file_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("crabrandr-dump-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dump.json");
        write_new(&path, "first").unwrap();
        assert!(write_new(&path, "second").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
