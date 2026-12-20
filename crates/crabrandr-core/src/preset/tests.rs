use super::*;
use crate::model::{Reflection, ResolvedLayout, Rotation, Scale, Setup};

fn mode(width: u32, height: u32, millihertz: u32) -> Mode {
    Mode {
        width,
        height,
        refresh: RefreshRate::from_millihertz(millihertz),
        interlaced: false,
    }
}

fn id(digit: char) -> MonitorId {
    format!("edid:{}", digit.to_string().repeat(64))
        .parse()
        .unwrap()
}

fn monitor(monitor: MonitorId, internal: bool, modes: &[Mode], preferred: Mode) -> PresetMonitor {
    PresetMonitor {
        monitor,
        internal,
        modes: modes.to_vec(),
        preferred_mode: Some(preferred),
    }
}

/// A 1920x1080 panel.
fn panel() -> PresetMonitor {
    let full_hd = mode(1920, 1080, 60_000);
    monitor(
        MonitorId::Internal,
        true,
        &[full_hd, mode(1280, 720, 60_000)],
        full_hd,
    )
}

/// An external monitor of `width`x`height`, also offering 1920x1080.
fn external(digit: char, width: u32, height: u32) -> PresetMonitor {
    let native = mode(width, height, 60_000);
    monitor(
        id(digit),
        false,
        &[native, mode(1920, 1080, 60_000), mode(1280, 720, 50_000)],
        native,
    )
}

const OPEN: Option<LidReading> = Some(LidReading::Lid(LidState::Open));
const CLOSED: Option<LidReading> = Some(LidReading::Lid(LidState::Closed));

fn settings(layout: &Layout, monitor: &MonitorId) -> OutputSettings {
    *layout.outputs[monitor]
        .settings()
        .unwrap_or_else(|| panic!("{monitor} is off"))
}

fn at(layout: &Layout, monitor: &MonitorId) -> (i32, i32) {
    let position = settings(layout, monitor).position;
    (position.x, position.y)
}

fn size(layout: &Layout, monitor: &MonitorId) -> (u32, u32) {
    let mode = settings(layout, monitor).mode;
    (mode.width, mode.height)
}

fn primaries(layout: &Layout) -> Vec<MonitorId> {
    layout
        .outputs
        .iter()
        .filter(|(_, config)| config.settings().is_some_and(|s| s.primary))
        .map(|(monitor, _)| monitor.clone())
        .collect()
}

/// A layout must pass what the apply path checks before it reaches a backend.
fn assert_applicable(layout: &Layout, monitors: &[PresetMonitor]) {
    let setup = Setup::new(
        monitors.iter().enumerate().map(|(i, m)| {
            (
                m.monitor.clone(),
                crate::model::ConnectorName::new(format!("OUT-{i}")),
            )
        }),
        None,
    )
    .unwrap();
    let resolved: ResolvedLayout = layout.resolve(&setup).unwrap();
    resolved.validate().unwrap();
    assert!(resolved.outputs.values().any(OutputConfig::is_enabled));
    assert_eq!(primaries(layout).len(), 1);
    for config in layout.outputs.values() {
        if let Some(settings) = config.settings() {
            assert_eq!(settings.rotation, Rotation::Normal);
            assert_eq!(settings.reflection, Reflection::Normal);
            assert_eq!(settings.scale, Scale::ONE);
        }
    }
}

/// Every preset that can be generated is applicable.
fn assert_all_applicable(monitors: &[PresetMonitor], lid: Option<LidReading>) {
    for (preset, result) in generate_all(monitors, lid) {
        if let Ok(layout) = result {
            assert_applicable(&layout, monitors);
            assert_eq!(layout.outputs.len(), monitors.len(), "{preset}");
        }
    }
}

#[test]
fn names_round_trip_and_unknown_names_list_the_presets() {
    for preset in Preset::ALL {
        assert_eq!(preset.name().parse::<Preset>(), Ok(preset));
    }
    let error = "side-by-side".parse::<Preset>().unwrap_err();
    assert_eq!(
        error.to_string(),
        "no preset named `side-by-side`; the presets are extend-right, extend-left, \
         extend-above, mirror, external-only, internal-only"
    );
}

#[test]
fn one_internal_panel_every_preset_that_can_shows_it_alone() {
    let monitors = [panel()];
    for preset in [
        Preset::ExtendRight,
        Preset::ExtendLeft,
        Preset::ExtendAbove,
        Preset::Mirror,
        Preset::InternalOnly,
    ] {
        let layout = generate(preset, &monitors, OPEN).unwrap();
        assert_eq!(at(&layout, &MonitorId::Internal), (0, 0), "{preset}");
        assert_eq!(primaries(&layout), [MonitorId::Internal], "{preset}");
    }
    assert_eq!(
        generate(Preset::ExternalOnly, &monitors, OPEN),
        Err(PresetError::NoExternalMonitor)
    );
    assert_all_applicable(&monitors, OPEN);
}

#[test]
fn one_external_monitor() {
    let monitors = [external('a', 2560, 1440)];
    for preset in [
        Preset::ExtendRight,
        Preset::ExtendLeft,
        Preset::ExtendAbove,
        Preset::ExternalOnly,
    ] {
        let layout = generate(preset, &monitors, None).unwrap();
        assert_eq!(at(&layout, &id('a')), (0, 0), "{preset}");
        assert_eq!(size(&layout, &id('a')), (2560, 1440), "{preset}");
    }
    // Alone, a mirror is the monitor at its highest resolution.
    let mirror = generate(Preset::Mirror, &monitors, None).unwrap();
    assert_eq!(size(&mirror, &id('a')), (2560, 1440));
    assert_eq!(
        generate(Preset::InternalOnly, &monitors, None),
        Err(PresetError::NoInternalPanel)
    );
    assert_all_applicable(&monitors, None);
}

#[test]
fn two_outputs_panel_and_external() {
    // The external monitor is given first: the panel still leads.
    let monitors = [external('a', 2560, 1440), panel()];
    let right = generate(Preset::ExtendRight, &monitors, OPEN).unwrap();
    assert_eq!(at(&right, &MonitorId::Internal), (0, 0));
    assert_eq!(at(&right, &id('a')), (1920, 0));
    assert_eq!(primaries(&right), [id('a')]);

    let left = generate(Preset::ExtendLeft, &monitors, OPEN).unwrap();
    assert_eq!(at(&left, &id('a')), (0, 0));
    assert_eq!(at(&left, &MonitorId::Internal), (2560, 0));
    assert_eq!(primaries(&left), [id('a')]);

    let above = generate(Preset::ExtendAbove, &monitors, OPEN).unwrap();
    assert_eq!(at(&above, &id('a')), (0, 0));
    assert_eq!(at(&above, &MonitorId::Internal), (0, 1440));
    assert_eq!(primaries(&above), [id('a')]);

    let external_only = generate(Preset::ExternalOnly, &monitors, OPEN).unwrap();
    assert_eq!(at(&external_only, &id('a')), (0, 0));
    assert_eq!(
        external_only.outputs[&MonitorId::Internal],
        OutputConfig::Disabled
    );

    let internal_only = generate(Preset::InternalOnly, &monitors, OPEN).unwrap();
    assert_eq!(at(&internal_only, &MonitorId::Internal), (0, 0));
    assert_eq!(primaries(&internal_only), [MonitorId::Internal]);
    assert_eq!(internal_only.outputs[&id('a')], OutputConfig::Disabled);

    assert_all_applicable(&monitors, OPEN);
}

#[test]
fn two_externals_without_a_panel() {
    let monitors = [external('a', 2560, 1440), external('b', 1920, 1200)];
    let right = generate(Preset::ExtendRight, &monitors, None).unwrap();
    assert_eq!(at(&right, &id('a')), (0, 0));
    assert_eq!(at(&right, &id('b')), (2560, 0));
    assert_eq!(primaries(&right), [id('a')]);

    let left = generate(Preset::ExtendLeft, &monitors, None).unwrap();
    assert_eq!(at(&left, &id('b')), (0, 0));
    assert_eq!(at(&left, &id('a')), (1920, 0));

    let above = generate(Preset::ExtendAbove, &monitors, None).unwrap();
    assert_eq!(at(&above, &id('b')), (0, 0));
    assert_eq!(at(&above, &id('a')), (0, 1200));

    let external_only = generate(Preset::ExternalOnly, &monitors, None).unwrap();
    assert_eq!(at(&external_only, &id('b')), (2560, 0));
    assert_eq!(
        generate(Preset::InternalOnly, &monitors, None),
        Err(PresetError::NoInternalPanel)
    );
    assert_all_applicable(&monitors, None);
}

#[test]
fn three_outputs() {
    let monitors = [
        panel(),
        external('a', 2560, 1440),
        external('b', 1920, 1200),
    ];
    let right = generate(Preset::ExtendRight, &monitors, OPEN).unwrap();
    assert_eq!(at(&right, &MonitorId::Internal), (0, 0));
    assert_eq!(at(&right, &id('a')), (1920, 0));
    assert_eq!(at(&right, &id('b')), (4480, 0));
    assert_eq!(primaries(&right), [id('a')]);

    let left = generate(Preset::ExtendLeft, &monitors, OPEN).unwrap();
    assert_eq!(at(&left, &id('b')), (0, 0));
    assert_eq!(at(&left, &id('a')), (1920, 0));
    assert_eq!(at(&left, &MonitorId::Internal), (4480, 0));

    let above = generate(Preset::ExtendAbove, &monitors, OPEN).unwrap();
    assert_eq!(at(&above, &id('b')), (0, 0));
    assert_eq!(at(&above, &id('a')), (0, 1200));
    assert_eq!(at(&above, &MonitorId::Internal), (0, 2640));

    let external_only = generate(Preset::ExternalOnly, &monitors, OPEN).unwrap();
    assert_eq!(at(&external_only, &id('a')), (0, 0));
    assert_eq!(at(&external_only, &id('b')), (2560, 0));

    let mirror = generate(Preset::Mirror, &monitors, OPEN).unwrap();
    for m in &monitors {
        assert_eq!(at(&mirror, &m.monitor), (0, 0));
        assert_eq!(size(&mirror, &m.monitor), (1920, 1080));
    }
    assert_all_applicable(&monitors, OPEN);
}

#[test]
fn four_outputs() {
    let monitors = [
        panel(),
        external('a', 2560, 1440),
        external('b', 1920, 1200),
        external('c', 3840, 2160),
    ];
    let right = generate(Preset::ExtendRight, &monitors, OPEN).unwrap();
    assert_eq!(at(&right, &id('c')), (6400, 0));
    let left = generate(Preset::ExtendLeft, &monitors, OPEN).unwrap();
    assert_eq!(at(&left, &id('c')), (0, 0));
    assert_eq!(at(&left, &MonitorId::Internal), (8320, 0));
    let above = generate(Preset::ExtendAbove, &monitors, OPEN).unwrap();
    assert_eq!(at(&above, &id('c')), (0, 0));
    assert_eq!(at(&above, &id('b')), (0, 2160));
    assert_eq!(at(&above, &id('a')), (0, 3360));
    assert_eq!(at(&above, &MonitorId::Internal), (0, 4800));
    let external_only = generate(Preset::ExternalOnly, &monitors, OPEN).unwrap();
    assert_eq!(at(&external_only, &id('c')), (4480, 0));
    assert_eq!(
        external_only.outputs[&MonitorId::Internal],
        OutputConfig::Disabled
    );
    let internal_only = generate(Preset::InternalOnly, &monitors, OPEN).unwrap();
    assert_eq!(internal_only.outputs[&id('c')], OutputConfig::Disabled);
    assert_eq!(
        primaries(&generate(Preset::Mirror, &monitors, OPEN).unwrap()),
        [id('a')]
    );
    assert_all_applicable(&monitors, OPEN);
}

#[test]
fn a_closed_lid_hides_the_panel_from_every_preset() {
    let monitors = [
        panel(),
        external('a', 2560, 1440),
        external('b', 1920, 1200),
    ];
    for preset in [
        Preset::ExtendRight,
        Preset::ExtendLeft,
        Preset::ExtendAbove,
        Preset::Mirror,
        Preset::ExternalOnly,
    ] {
        let layout = generate(preset, &monitors, CLOSED).unwrap();
        assert_eq!(
            layout.outputs[&MonitorId::Internal],
            OutputConfig::Disabled,
            "{preset}"
        );
        assert!(layout.outputs[&id('a')].is_enabled(), "{preset}");
    }
    let right = generate(Preset::ExtendRight, &monitors, CLOSED).unwrap();
    assert_eq!(at(&right, &id('a')), (0, 0));
    assert_eq!(at(&right, &id('b')), (2560, 0));
    assert_eq!(
        generate(Preset::InternalOnly, &monitors, CLOSED),
        Err(PresetError::LidClosed)
    );
    assert_all_applicable(&monitors, CLOSED);
}

#[test]
fn a_closed_lid_keeps_the_panel_when_nothing_else_can_be_used() {
    let monitors = [panel()];
    let layout = generate(Preset::InternalOnly, &monitors, CLOSED).unwrap();
    assert!(layout.outputs[&MonitorId::Internal].is_enabled());
    // An external monitor without any mode cannot take over.
    let dark = PresetMonitor {
        modes: Vec::new(),
        preferred_mode: None,
        ..external('a', 1, 1)
    };
    let monitors = [panel(), dark];
    let layout = generate(Preset::ExtendRight, &monitors, CLOSED).unwrap();
    assert!(layout.outputs[&MonitorId::Internal].is_enabled());
    assert_eq!(layout.outputs[&id('a')], OutputConfig::Disabled);
}

#[test]
fn an_unknown_or_open_lid_keeps_the_panel() {
    let monitors = [panel(), external('a', 2560, 1440)];
    for lid in [None, OPEN, Some(LidReading::NoLid)] {
        let layout = generate(Preset::ExtendRight, &monitors, lid).unwrap();
        assert!(layout.outputs[&MonitorId::Internal].is_enabled());
    }
}

#[test]
fn a_monitor_with_no_mode_is_left_off() {
    let dark = PresetMonitor {
        modes: Vec::new(),
        preferred_mode: None,
        ..external('b', 1, 1)
    };
    let monitors = [panel(), dark.clone(), external('a', 2560, 1440)];
    for preset in Preset::ALL {
        if let Ok(layout) = generate(preset, &monitors, OPEN) {
            assert_eq!(layout.outputs[&id('b')], OutputConfig::Disabled, "{preset}");
        }
    }
    let right = generate(Preset::ExtendRight, &monitors, OPEN).unwrap();
    assert_eq!(at(&right, &id('a')), (1920, 0));
    assert_all_applicable(&monitors, OPEN);
    assert_eq!(
        generate(Preset::ExtendRight, &[dark], OPEN),
        Err(PresetError::NoUsableMonitor)
    );
    assert_eq!(
        generate(Preset::ExtendRight, &[], OPEN),
        Err(PresetError::NoUsableMonitor)
    );
}

#[test]
fn without_a_preferred_mode_the_best_listed_mode_is_used() {
    let interlaced = Mode {
        interlaced: true,
        ..mode(3840, 2160, 30_000)
    };
    let no_preference = PresetMonitor {
        monitor: id('a'),
        internal: false,
        modes: vec![
            mode(1280, 720, 60_000),
            interlaced,
            mode(1920, 1080, 30_000),
            mode(1920, 1080, 60_000),
            mode(1920, 1080, 120_000),
            mode(1600, 1200, 60_000),
        ],
        preferred_mode: None,
    };
    let layout = generate(Preset::ExtendRight, &[no_preference], OPEN).unwrap();
    let chosen = settings(&layout, &id('a')).mode;
    // Not the interlaced 4K; of the 1920x1080 modes the fastest.
    assert_eq!((chosen.width, chosen.height), (1920, 1080));
    assert_eq!(chosen.refresh, RefreshRate::from_millihertz(120_000));
    assert!(!chosen.interlaced);
}

#[test]
fn the_preferred_mode_wins_over_a_larger_listed_mode() {
    let preferred = mode(1920, 1080, 60_000);
    let monitor = PresetMonitor {
        monitor: id('a'),
        internal: false,
        modes: vec![mode(3840, 2160, 30_000), preferred],
        preferred_mode: Some(preferred),
    };
    let layout = generate(Preset::ExtendRight, &[monitor], OPEN).unwrap();
    assert_eq!(settings(&layout, &id('a')).mode, preferred.into());
}

#[test]
fn modes_without_a_refresh_rate_are_used_and_rank_last() {
    let unrated = Mode {
        refresh: None,
        ..mode(1920, 1080, 0)
    };
    let monitor = PresetMonitor {
        monitor: id('a'),
        internal: false,
        modes: vec![unrated, mode(1920, 1080, 59_000)],
        preferred_mode: None,
    };
    let layout = generate(Preset::ExtendRight, &[monitor], OPEN).unwrap();
    assert_eq!(
        settings(&layout, &id('a')).mode.refresh,
        RefreshRate::from_millihertz(59_000)
    );

    // A monitor that only has unrated modes asks for any rate.
    let only_unrated = PresetMonitor {
        monitor: id('a'),
        internal: false,
        modes: vec![unrated],
        preferred_mode: Some(unrated),
    };
    let other = PresetMonitor {
        modes: vec![mode(1920, 1080, 60_000)],
        ..external('b', 1920, 1080)
    };
    let monitors = [only_unrated, other];
    let mirror = generate(Preset::Mirror, &monitors, OPEN).unwrap();
    assert_eq!(settings(&mirror, &id('a')).mode.refresh, None);
    assert_eq!(
        settings(&mirror, &id('b')).mode.refresh,
        RefreshRate::from_millihertz(60_000)
    );
    assert_all_applicable(&monitors, OPEN);
}

#[test]
fn mirror_picks_the_highest_common_resolution_by_area_then_width() {
    // Common: 1920x1080 (2 073 600), 1600x1200 (1 920 000), 1280x1024. 4K is not common.
    let a = monitor(
        id('a'),
        false,
        &[
            mode(3840, 2160, 60_000),
            mode(1920, 1080, 60_000),
            mode(1600, 1200, 60_000),
            mode(1280, 1024, 60_000),
        ],
        mode(3840, 2160, 60_000),
    );
    let b = monitor(
        id('b'),
        false,
        &[
            mode(1920, 1080, 60_000),
            mode(1600, 1200, 60_000),
            mode(1280, 1024, 60_000),
        ],
        mode(1920, 1080, 60_000),
    );
    let layout = generate(Preset::Mirror, &[a.clone(), b.clone()], OPEN).unwrap();
    assert_eq!(size(&layout, &id('a')), (1920, 1080));
    assert_eq!(size(&layout, &id('b')), (1920, 1080));

    // Equal area: the wider one wins (1600x900 and 1440x1000 are both 1 440 000).
    let c = monitor(
        id('c'),
        false,
        &[mode(1440, 1000, 60_000), mode(1600, 900, 60_000)],
        mode(1600, 900, 60_000),
    );
    let d = monitor(
        id('d'),
        false,
        &[mode(1600, 900, 60_000), mode(1440, 1000, 60_000)],
        mode(1440, 1000, 60_000),
    );
    let layout = generate(Preset::Mirror, &[c, d], OPEN).unwrap();
    assert_eq!(size(&layout, &id('c')), (1600, 900));
    assert_eq!(size(&layout, &id('d')), (1600, 900));
}

#[test]
fn mirror_gives_each_output_its_own_best_rate_for_the_resolution() {
    let a = monitor(
        id('a'),
        false,
        &[
            mode(2560, 1440, 144_000),
            mode(1920, 1080, 60_000),
            mode(1920, 1080, 144_000),
            Mode {
                interlaced: true,
                ..mode(1920, 1080, 200_000)
            },
        ],
        mode(2560, 1440, 144_000),
    );
    // Prefers 1920x1080 at 50 Hz, which is also the common resolution.
    let b = monitor(
        id('b'),
        false,
        &[mode(1920, 1080, 50_000), mode(1920, 1080, 75_000)],
        mode(1920, 1080, 50_000),
    );
    let layout = generate(Preset::Mirror, &[a, b], OPEN).unwrap();
    let a = settings(&layout, &id('a')).mode;
    let b = settings(&layout, &id('b')).mode;
    assert_eq!(a.refresh, RefreshRate::from_millihertz(144_000));
    assert!(!a.interlaced);
    // The preferred mode, when it has the resolution, over a faster one.
    assert_eq!(b.refresh, RefreshRate::from_millihertz(50_000));
}

#[test]
fn mirror_without_a_common_resolution_is_refused() {
    let a = monitor(
        id('a'),
        false,
        &[mode(1024, 768, 60_000)],
        mode(1024, 768, 60_000),
    );
    let b = monitor(
        id('b'),
        false,
        &[mode(1920, 1080, 60_000)],
        mode(1920, 1080, 60_000),
    );
    let monitors = [a, b];
    assert_eq!(
        generate(Preset::Mirror, &monitors, OPEN),
        Err(PresetError::NoCommonResolution)
    );
    // The other presets still work for the same monitors.
    assert!(generate(Preset::ExtendRight, &monitors, OPEN).is_ok());
}

#[test]
fn mirror_considers_the_preferred_mode_even_if_the_list_lacks_it() {
    let preferred = mode(1920, 1080, 60_000);
    let a = PresetMonitor {
        monitor: id('a'),
        internal: false,
        modes: Vec::new(),
        preferred_mode: Some(preferred),
    };
    let layout = generate(Preset::Mirror, &[a, panel()], OPEN).unwrap();
    assert_eq!(size(&layout, &id('a')), (1920, 1080));
}

#[test]
fn generated_outputs_are_unscaled_so_positions_follow_mode_widths() {
    // Every used output is unscaled, so the next one starts exactly one mode width further,
    // however large the monitor's native mode.
    let layout = generate(
        Preset::ExtendRight,
        &[panel(), external('a', 3840, 2160)],
        OPEN,
    )
    .unwrap();
    for config in layout.outputs.values() {
        assert_eq!(config.settings().unwrap().scale, Scale::ONE);
    }
    assert_eq!(at(&layout, &id('a')), (1920, 0));
}

#[test]
fn generated_layouts_survive_a_toml_round_trip() {
    let layout = generate(
        Preset::ExtendRight,
        &[panel(), external('a', 2560, 1440)],
        OPEN,
    )
    .unwrap();
    let text = toml::to_string(&layout).unwrap();
    assert_eq!(toml::from_str::<Layout>(&text).unwrap(), layout);
}

#[test]
fn the_primary_is_the_first_external_in_every_extend_preset() {
    let with_panel = [
        panel(),
        external('a', 2560, 1440),
        external('b', 1920, 1080),
    ];
    let externals_only = [external('a', 2560, 1440), external('b', 1920, 1080)];
    let three = [
        external('a', 2560, 1440),
        external('b', 1920, 1080),
        external('c', 1920, 1200),
    ];
    for monitors in [&with_panel[..], &externals_only[..], &three[..]] {
        let first = monitors
            .iter()
            .find(|m| !m.internal)
            .unwrap()
            .monitor
            .clone();
        for preset in [
            Preset::ExtendRight,
            Preset::ExtendLeft,
            Preset::ExtendAbove,
            Preset::Mirror,
            Preset::ExternalOnly,
        ] {
            let layout = generate(preset, monitors, OPEN).unwrap();
            assert_eq!(primaries(&layout), vec![first.clone()], "{preset}");
        }
    }
}
