use super::*;
const PLANET: &str = "NAME Sector 4\nGAIN 13 dBi\nHORIZONTAL 4\n0 0\n90 30\n180 20\n270 15\nVERTICAL 4\n0 3\n90 8\n180 17\n270 1";
const ADF: &str = "REVNUM:,NSMA WG16.99.050\nMODNUM:,Panel 9\nGUNITS:,DBI/DBR\nNOFREQ:,1\nPATFRE:,915\nNUMCUT:,2\nPATCUT:,EL\nPOLARI:,V/V\nNUPOIN:,3\nFSTLST:,-90,90\n-90,-17,\n0,-1,\n90,-7,\nPATCUT:,AZ\nPOLARI:,V/V\nNUPOIN:,3\nFSTLST:,-180,90\n-180,-20,\n0,0,\n90,-12,0\nENDFIL:,EOF";

fn parse(text: &str, format: PatternFormat) -> Result<MeasuredAntennaPattern, String> {
    parse_pattern(text.as_bytes(), "fixture", format, &AtomicBool::new(false))
}

#[test]
fn msi_and_pln_convert_loss_and_clockwise_downtilt_and_share_the_same_reader() {
    let root = tempfile::tempdir().unwrap();
    for extension in ["MsI", "pln"] {
        let path = root.path().join(format!("sample.{extension}"));
        std::fs::write(&path, PLANET).unwrap();
        let result = import_pattern(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(result.name, "Sector 4");
        assert_eq!(result.azimuth_offset_db(-90.), -15.);
        assert_eq!(result.elevation_offset_db(-90.), Some(-7.));
        assert_eq!(result.elevation_offset_db(90.), Some(0.));
    }
}
#[test]
fn radio_mobile_zenith_horizon_nadir_and_rear_samples_keep_their_orientation() {
    let mut rows = vec!["0"; 720];
    for (i, value) in [
        (10, "-10"),
        (360, "-11"),
        (450, "-1"),
        (540, "-12"),
        (719, "-31"),
    ] {
        rows[i] = value;
    }
    let pattern = parse(&rows.join("\n"), PatternFormat::RadioMobile).unwrap();
    assert_eq!(pattern.azimuth_offset_db(10.), -10.);
    for (angle, gain) in [(90., -11.), (0., -1.), (-90., -12.), (91., -31.)] {
        assert_eq!(pattern.elevation_offset_db(angle), Some(gain));
    }
    for n in [540, 541] {
        assert!(parse(&rows[..n].join("\n"), PatternFormat::RadioMobile).is_ok());
    }
}
#[test]
fn nsma_signed_coordinates_and_optional_phase_normalize_independent_peaks() {
    let pattern = parse(ADF, PatternFormat::Adf).unwrap();
    assert_eq!(pattern.name, "Panel 9");
    assert_eq!(pattern.azimuth_offset_db(180.), -20.);
    assert_eq!(pattern.elevation_offset_db(-90.), Some(-16.));
    assert_eq!(pattern.elevation_offset_db(0.), Some(0.));
}

#[test]
fn malformed_and_ambiguous_inputs_are_not_silently_combined() {
    for bad in [
        PLANET.replace("0 0", "0 NaN"),
        PLANET.replace("180 20", "90 20"),
        PLANET.replace("90 30", "90 -3"),
        PLANET.replace("VERTICAL 4", "VERTICAL 4294967296"),
        PLANET.replace("VERTICAL 4", "HORIZONTAL 4"),
        format!("{PLANET}\n1 2"),
        "HORIZONTAL 3\n0 0\n1 1".into(),
    ] {
        assert!(parse(&bad, PatternFormat::Planet).is_err(), "{bad}");
    }
    for bad in [
        ADF.replace("90,-7", "90,Inf"),
        ADF.replace("V/V", "V/H"),
        ADF.replace("DBI/DBR", "DBI/LIN"),
        ADF.replace("PATCUT:,EL", "PATCUT:,AZ"),
        ADF.replace("NOFREQ:,1", "NOFREQ:,2"),
        ADF.replace("NUPOIN:,3", "NUPOIN:,4"),
        ADF.replace("-180,90", "-180,91"),
        ADF.replace("ENDFIL:,EOF", ""),
        ADF.replace("0,0,", "90,0,"),
        ADF.replace("90,-12,0", "90,-12,NaN"),
    ] {
        assert!(parse(&bad, PatternFormat::Adf).is_err(), "{bad}");
    }
    for bad in [
        "0\n".repeat(719),
        "0\n".repeat(721),
        "1\n".repeat(720),
        "NaN\n".repeat(720),
    ] {
        assert!(parse(&bad, PatternFormat::RadioMobile).is_err());
    }
}
#[test]
fn every_reader_honors_byte_limits_encoding_and_cancellation() {
    let large = vec![b'a'; MAX_PATTERN_BYTES + 1];
    for format in [
        PatternFormat::Csv,
        PatternFormat::Adf,
        PatternFormat::Planet,
        PatternFormat::RadioMobile,
    ] {
        for bytes in [&large[..], &[255, 0], &[]] {
            assert!(parse_pattern(bytes, "fixture", format, &AtomicBool::new(false)).is_err());
        }
        assert!(
            parse_pattern(b"123", "fixture", format, &AtomicBool::new(true))
                .unwrap_err()
                .contains("cancel")
        );
    }
}
