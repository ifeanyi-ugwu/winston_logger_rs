use std::process::Command;

#[test]
fn every_logger_delivers_every_record_unchanged() {
    let output = Command::new(env!("CARGO_BIN_EXE_logmark"))
        .arg("verify")
        .output()
        .expect("run logmark verify");
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{report}");
    assert_eq!(report.lines().count(), 16, "{report}");
}
