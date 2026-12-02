use super::*;

#[test]
fn parse_watts_accepts_units_and_rounds_mw() {
    assert_eq!(parse_watts("88").unwrap(), 88);
    assert_eq!(parse_watts("88W").unwrap(), 88);
    assert_eq!(parse_watts("88w").unwrap(), 88);
    assert_eq!(parse_watts(" 142 W ").unwrap(), 142);
    assert_eq!(parse_watts("88000mW").unwrap(), 88);
    assert_eq!(parse_watts("88000mw").unwrap(), 88);
    assert_eq!(parse_watts("88500mW").unwrap(), 89);
    assert_eq!(parse_watts("88499mW").unwrap(), 88);
}

#[test]
fn parse_watts_rejects_invalid_values() {
    assert!(parse_watts("").is_err());
    assert!(parse_watts("0").is_err());
    assert!(parse_watts("0W").is_err());
    assert!(parse_watts("500mW").is_err());
    assert!(parse_watts("-10W").is_err());
    assert!(parse_watts("abc").is_err());
    assert!(parse_watts("999999999999999999999W").is_err());
    assert!(parse_watts("5000000000W").is_err());
}

#[test]
fn parse_amps_accepts_units_and_rejects_invalid() {
    assert_eq!(parse_amps("75").unwrap(), 75);
    assert_eq!(parse_amps("75A").unwrap(), 75);
    assert_eq!(parse_amps("75a").unwrap(), 75);
    assert_eq!(parse_amps("75000mA").unwrap(), 75);
    assert_eq!(parse_amps("75000ma").unwrap(), 75);
    assert_eq!(parse_amps("75600mA").unwrap(), 76);

    assert!(parse_amps("0").is_err());
    assert!(parse_amps("999mA").is_err());
    assert!(parse_amps("-75A").is_err());
    assert!(parse_amps("75W").is_err());
}

#[test]
fn parse_celsius_accepts_formats_and_rejects_invalid() {
    assert_eq!(parse_celsius("85").unwrap(), 85);
    assert_eq!(parse_celsius("85C").unwrap(), 85);
    assert_eq!(parse_celsius("85c").unwrap(), 85);
    assert_eq!(parse_celsius("85°C").unwrap(), 85);
    assert_eq!(parse_celsius(" 95 °c ").unwrap(), 95);

    assert!(parse_celsius("0").is_err());
    assert!(parse_celsius("-10C").is_err());
    assert!(parse_celsius("85F").is_err());
}

#[test]
fn parse_mhz_accepts_mhz_and_ghz() {
    assert_eq!(parse_mhz("5550").unwrap(), 5550);
    assert_eq!(parse_mhz("5550MHz").unwrap(), 5550);
    assert_eq!(parse_mhz("5550mhz").unwrap(), 5550);
    assert_eq!(parse_mhz("5.55GHz").unwrap(), 5550);
    assert_eq!(parse_mhz("5.55ghz").unwrap(), 5550);
    assert_eq!(parse_mhz("6GHz").unwrap(), 6000);
    assert_eq!(parse_mhz("5.725 GHz").unwrap(), 5725);

    assert!(parse_mhz("0").is_err());
    assert!(parse_mhz("0GHz").is_err());
    assert!(parse_mhz("-5GHz").is_err());
    assert!(parse_mhz("NaNGHz").is_err());
    assert!(parse_mhz("5.5.5GHz").is_err());
    assert!(parse_mhz("5550kHz").is_err());
}

#[test]
fn parse_core_assignments_handles_single_range_list_and_multi() {
    assert_eq!(parse_core_assignments("0=-25", 8).unwrap(), vec![(0, -25)]);
    assert_eq!(
        parse_core_assignments("2..7=-20", 8).unwrap(),
        vec![(2, -20), (3, -20), (4, -20), (5, -20), (6, -20), (7, -20)]
    );
    assert_eq!(
        parse_core_assignments("2..=4=-10", 8).unwrap(),
        vec![(2, -10), (3, -10), (4, -10)]
    );
    assert_eq!(
        parse_core_assignments("2..=4,6=-10", 8).unwrap(),
        vec![(2, -10), (3, -10), (4, -10), (6, -10)]
    );
    assert_eq!(
        parse_core_assignments("0,2,4=-15", 8).unwrap(),
        vec![(0, -15), (2, -15), (4, -15)]
    );
    assert_eq!(
        parse_core_assignments("0=-25,1=-20,2..4=-15", 8).unwrap(),
        vec![(0, -25), (1, -20), (2, -15), (3, -15), (4, -15)]
    );
    assert_eq!(
        parse_core_assignments("0,1=-25;2,3=+5", 8).unwrap(),
        vec![(0, -25), (1, -25), (2, 5), (3, 5)]
    );
}

#[test]
fn parse_core_assignments_rejects_out_of_bounds_and_malformed() {
    assert!(matches!(
        parse_core_assignments("8=-20", 8),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(matches!(
        parse_core_assignments("2..8=-20", 8),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(parse_core_assignments("7..2=-20", 8).is_err());
    assert!(parse_core_assignments("0,2", 8).is_err());
    assert!(parse_core_assignments("", 8).is_err());
    assert!(parse_core_assignments("0=-25", 0).is_err());
    assert!(parse_core_assignments("0=abc", 8).is_err());
    assert!(parse_core_assignments("0=-25=-10", 8).is_err());
    assert!(parse_core_assignments("2..=4", 8).is_err());
}

#[test]
fn parse_shaper_temps_handles_bands_and_all() {
    assert_eq!(
        parse_shaper_temps("low=-10,med=-15,high=-5").unwrap(),
        vec![
            (TempBand::Low, -10),
            (TempBand::Med, -15),
            (TempBand::High, -5),
        ]
    );
    assert_eq!(
        parse_shaper_temps("all=-10").unwrap(),
        vec![
            (TempBand::Low, -10),
            (TempBand::Med, -10),
            (TempBand::High, -10),
        ]
    );
    assert_eq!(
        parse_shaper_temps("all=-10,high=-5").unwrap(),
        vec![
            (TempBand::Low, -10),
            (TempBand::Med, -10),
            (TempBand::High, -5),
        ]
    );
    assert!(parse_shaper_temps("ultra=-5").is_err());
    assert!(parse_shaper_temps("").is_err());
    assert!(parse_shaper_temps("low").is_err());
}

#[test]
fn parse_duration_supports_ms_secs_mins_hours() {
    assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
    assert_eq!(parse_duration_ms("30").unwrap(), 30_000);
    assert_eq!(parse_duration_ms("30s").unwrap(), 30_000);
    assert_eq!(parse_duration_ms("1m").unwrap(), 60_000);
    assert_eq!(parse_duration_ms("2h").unwrap(), 7_200_000);

    assert_eq!(parse_duration_secs("30").unwrap(), 30);
    assert_eq!(parse_duration_secs("30s").unwrap(), 30);
    assert_eq!(parse_duration_secs("1m").unwrap(), 60);
    assert_eq!(parse_duration_secs("500ms").unwrap(), 1);
    assert_eq!(parse_duration_secs("1500ms").unwrap(), 2);

    assert!(parse_duration_ms("0").is_err());
    assert!(parse_duration_ms("0ms").is_err());
    assert!(parse_duration_secs("-5s").is_err());
    assert!(parse_duration_secs("10d").is_err());
}

#[test]
fn validators_enforce_hard_and_soft_bounds() {
    let zen5_co = CoBounds {
        min: -50,
        max: 50,
        soft_min: -35,
    };
    assert!(validate_co_margin("co", -35, zen5_co, false).is_ok());
    assert!(matches!(
        validate_co_margin("co", -40, zen5_co, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(validate_co_margin("co", -40, zen5_co, true).is_ok());
    assert!(matches!(
        validate_co_margin("co", -51, zen5_co, true),
        Err(Error::OutOfBounds { .. })
    ));

    // Tctl hard ceiling is 95°C on desktop even with allow_extreme
    assert!(validate_tctl_celsius(95, false).is_ok());
    assert!(matches!(
        validate_tctl_celsius(96, false),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(matches!(
        validate_tctl_celsius(96, true),
        Err(Error::OutOfBounds { .. })
    ));
    assert_eq!(tctl_max_c_for(Codename::GraniteRidge), 95);
    assert_eq!(tctl_max_c_for(Codename::Cezanne), 105);
    assert!(matches!(
        validate_tctl_celsius_for(Codename::GraniteRidge, 100, true),
        Err(Error::OutOfBounds { .. })
    ));
    // Mobile APU (e.g. Ryzen 7 5800H Cezanne with 100-105°C TjMax): soft 95°C, hard 105°C
    assert!(validate_tctl_celsius_for(Codename::Cezanne, 95, false).is_ok());
    assert!(matches!(
        validate_tctl_celsius_for(Codename::Cezanne, 100, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(validate_tctl_celsius_for(Codename::Cezanne, 100, true).is_ok());
    assert!(validate_tctl_celsius_for(Codename::Cezanne, 105, true).is_ok());
    assert!(matches!(
        validate_tctl_celsius_for(Codename::Cezanne, 106, true),
        Err(Error::OutOfBounds { .. })
    ));

    assert!(validate_pbo_scalar(1).is_ok());
    assert!(validate_pbo_scalar(10).is_ok());
    assert!(matches!(
        validate_pbo_scalar(0),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(matches!(
        validate_pbo_scalar(11),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(validate_pbo_scalar_checked(4, false).is_ok());
    assert!(matches!(
        validate_pbo_scalar_checked(5, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(validate_pbo_scalar_checked(10, true).is_ok());

    // Unified shaper, iGPU CO, and APU bounds match live ops
    assert!(matches!(
        validate_shaper_margin("shaper", 31, true),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(matches!(
        validate_igpu_co_margin("igpu", -26, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(matches!(
        validate_igpu_co_margin("igpu", -31, true),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(validate_apu_fast_watts("apu.fast_w", 115, false).is_ok());
    assert!(matches!(
        validate_apu_watts("apu.stapm_w", 115, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    // OEM EC-governed mobile profiles (e.g. Ryzen 9 6900HX factory STAPM=204W, Slow=170W, #24)
    assert!(matches!(
        validate_apu_watts("apu.stapm_w", 204, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(validate_apu_watts("apu.stapm_w", 204, true).is_ok());
    assert!(validate_apu_fast_watts("apu.fast_w", 204, true).is_ok());
    assert!(validate_apu_watts("apu.stapm_w", APU_POWER_MAX_W, true).is_ok());
    assert!(matches!(
        validate_apu_watts("apu.stapm_w", APU_POWER_MAX_W + 1, true),
        Err(Error::OutOfBounds { .. })
    ));
    assert!(matches!(
        validate_skin_temp_celsius("apu.apu_skin_temp_c", 85, false),
        Err(Error::ExtremeValueBlocked { .. })
    ));
    assert!(validate_skin_temp_celsius("apu.apu_skin_temp_c", 100, true).is_ok());
    assert!(validate_skin_temp_celsius("apu.apu_skin_temp_c", 105, true).is_ok());
    assert!(matches!(
        validate_skin_temp_celsius("apu.apu_skin_temp_c", 106, true),
        Err(Error::OutOfBounds { .. })
    ));
}
