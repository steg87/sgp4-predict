use std::process::Command;

#[test]
fn test_illumination_cli() {
    let tle_file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sentinel-2c.tle");

    let status = Command::new(env!("CARGO_BIN_EXE_sgp4-predict"))
        .args([
            "illumination",
            "--start",
            "2025-12-22 12:00:00",
            "--duration",
            "1d",
            "--tle-file",
            tle_file,
        ])
        .status()
        .expect("failed to run sgp4-predict");

    assert!(status.success());
}

#[test]
fn test_illumination_cli_conical_reports_penumbra() {
    let tle_file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sentinel-2c.tle");

    let output = Command::new(env!("CARGO_BIN_EXE_sgp4-predict"))
        .args([
            "illumination",
            "--start",
            "2025-12-22 12:00:00",
            "--duration",
            "2h",
            "--tle-file",
            tle_file,
            "--shadow-model",
            "conical",
            "--format",
            "csv",
        ])
        .output()
        .expect("failed to run sgp4-predict");

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(",Penumbra,"), "{stdout}");
}
