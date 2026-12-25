use super::*;

fn parsed(arguments: &[&str]) -> Result<QualityFlags, QualityError> {
    parse_quality_flags(
        arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
    )
}

fn settings(arguments: &[&str]) -> QualitySettings {
    parsed(arguments).unwrap().quality.unwrap()
}

/// The shell's flags as the spec has them: a preset is the base, the scale is a percent,
/// the bitrate is in megabits, and the mode, when not given, is manual for the flags that
/// choose a size or a priority.
#[test]
fn the_flags_make_the_settings_the_spec_says() {
    let manual_half = settings(&["--scale", "50"]);
    assert_eq!(
        manual_half,
        QualitySettings {
            mode: QualityMode::Manual,
            scale_permille: 500,
            reduce_audio: false,
            ..QualitySettings::default()
        }
    );
    assert_eq!(settings(&["--priority", "0"]).mode, QualityMode::Manual);
    assert_eq!(
        settings(&["--preset", "native"]),
        QualitySettings::preset(QualityPreset::Native)
    );
    assert_eq!(
        settings(&["--preset", "sharp-text"]),
        QualitySettings::preset(QualityPreset::SharpText)
    );
    let low = settings(&["--max-fps", "60", "--preset", "low-bandwidth"]);
    assert_eq!(
        low,
        QualitySettings {
            max_fps: 60,
            ..QualitySettings::preset(QualityPreset::LowBandwidth)
        }
    );
    // The mode given wins, and sound reduction follows it.
    let auto = settings(&["--preset", "smooth-motion", "--quality", "auto"]);
    assert_eq!(
        (auto.mode, auto.reduce_audio, auto.priority),
        (QualityMode::Auto, true, 0)
    );
    // A limit or the filter alone is auto.
    let limited = settings(&["--max-bitrate", "2.5", "--filter", "sharp"]);
    assert_eq!(
        limited,
        QualitySettings {
            mode: QualityMode::Auto,
            reduce_audio: true,
            max_bitrate_kbps: 2500,
            filter: QualityFilter::Sharp,
            ..QualitySettings::default()
        }
    );
    assert_eq!(settings(&["--max-bitrate", "40"]).max_bitrate_kbps, 40_000);
    assert_eq!(settings(&["--max-bitrate", "0.5"]).max_bitrate_kbps, 500);
    assert_eq!(settings(&["--max-bitrate", "1.234"]).max_bitrate_kbps, 1234);
    assert_eq!(settings(&["--scale", "100"]).scale_permille, 1000);
    assert_eq!(settings(&["--scale", "10"]).scale_permille, 100);
    assert_eq!(settings(&["--max-fps", "240"]).max_fps, 240);
    assert!(!settings(&["--quality", "manual"]).reduce_audio);
}

/// Auto becomes the built-in default only by its pre-registered rule (spec section 14),
/// which rejected: the default is manual at the window fit, priority 2, no limits, with
/// sound reduction off as in every manual setting.
#[test]
fn the_built_in_default_is_manual_at_the_window_fit() {
    assert_eq!(
        QualitySettings::default(),
        QualitySettings {
            mode: QualityMode::Manual,
            scale_permille: 1000,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            reduce_audio: false,
            filter: QualityFilter::Auto,
        }
    );
}

#[test]
fn no_remember_alone_asks_for_no_settings() {
    let none = QualityFlags {
        quality: None,
        forget_quality: false,
    };
    assert_eq!(parsed(&[]), Ok(none));
    let forget = parsed(&["--no-remember"]).unwrap();
    assert_eq!((forget.quality, forget.forget_quality), (None, true));
    let both = parsed(&["--scale", "70", "--no-remember"]).unwrap();
    assert!(both.forget_quality);
    assert_eq!(both.quality.unwrap().scale_permille, 700);
}

#[test]
fn a_flag_outside_the_list_twice_out_of_range_or_without_its_value_is_refused() {
    let refused: &[&[&str]] = &[
        &["--scale"],
        &["--scale", "9"],
        &["--scale", "101"],
        &["--scale", "50.5"],
        &["--scale", "+50"],
        &["--scale", ""],
        &["--priority", "5"],
        &["--priority", "-1"],
        &["--max-fps", "4"],
        &["--max-fps", "241"],
        &["--max-fps", "0"],
        &["--max-bitrate", "0.499"],
        &["--max-bitrate", "0"],
        &["--max-bitrate", "1.2345"],
        &["--max-bitrate", "1."],
        &["--max-bitrate", ".5"],
        &["--max-bitrate", "1e3"],
        &["--max-bitrate", "99999999"],
        &["--quality", "Auto"],
        &["--preset", "sharp_text"],
        &["--filter", "nearest"],
        &["--scale", "50", "--scale", "60"],
        &["--no-remember", "--no-remember"],
        &["--fault", "drop_all"],
        &["50"],
        &["--scale=50"],
    ];
    for arguments in refused {
        assert_eq!(
            parsed(arguments),
            Err(QualityError::Invalid),
            "{arguments:?}"
        );
    }
}

#[test]
fn every_setting_the_flags_make_is_in_the_wires_ranges() {
    for arguments in [
        &["--scale", "10", "--max-fps", "5", "--max-bitrate", "0.5"][..],
        &["--preset", "low-bandwidth"],
        &["--priority", "4", "--max-fps", "240"],
    ] {
        assert!(is_in_range(&settings(arguments)), "{arguments:?}");
    }
    let outside = [
        QualitySettings {
            scale_permille: 0,
            ..QualitySettings::default()
        },
        QualitySettings {
            scale_permille: 1001,
            ..QualitySettings::default()
        },
        QualitySettings {
            priority: 5,
            ..QualitySettings::default()
        },
        QualitySettings {
            max_fps: 4,
            ..QualitySettings::default()
        },
        QualitySettings {
            max_fps: 241,
            ..QualitySettings::default()
        },
        QualitySettings {
            max_bitrate_kbps: 499,
            ..QualitySettings::default()
        },
    ];
    for settings in outside {
        assert!(!is_in_range(&settings), "{settings:?}");
    }
}
