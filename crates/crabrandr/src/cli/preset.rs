//! `crabrandr preset <name>`: apply a built-in preset (SPEC R-CHO-1, R-CHO-5).

use std::io::Write;

use anyhow::Context;
use crabrandr_core::preset::{PresetMonitor, generate};

use crate::{client::IO_TIMEOUT, engine::LayoutSource};

use super::{
    Current, Env, PresetArgs,
    apply::{Applying, apply_through_engine},
};

pub(super) fn run(
    args: &PresetArgs,
    json: bool,
    env: &mut Env,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let current = Current::read(&*env.backend, env.lid, env.lid_aware)?;
    let monitors: Vec<_> = current
        .monitors
        .into_iter()
        .map(|connected| PresetMonitor {
            internal: connected.connector.is_internal(),
            monitor: connected.monitor,
            modes: connected.modes,
            preferred_mode: connected.preferred_mode,
        })
        .collect();
    let name = args.name.name();
    let layout = generate(args.name, &monitors, env.lid)
        .with_context(|| format!("cannot apply the preset `{name}`"))?;
    // A preset is an ad-hoc layout: applied and saved like any layout the user picks
    // (R-PROF-7, R-CHO-4), through the same path as `apply`.
    let what = Applying {
        source: LayoutSource::Layout(layout),
        kind: "preset",
        name,
        save: !args.no_save,
    };
    apply_through_engine(what, json, env, out, IO_TIMEOUT)
}
