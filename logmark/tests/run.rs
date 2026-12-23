use std::process::Command;

use serde_json::Value;

#[test]
fn a_run_times_every_cell_and_saves_what_it_reports() {
    let saved = std::env::temp_dir().join(format!("logmark-run-test-{}.json", std::process::id()));
    let output = Command::new(env!("CARGO_BIN_EXE_logmark"))
        .args(["run", "--only", "slog,winston", "--rounds", "6"])
        .args(["--records", "2000", "--save"])
        .arg(&saved)
        .output()
        .expect("run logmark");
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{report}");

    let run: Value = serde_json::from_str(&std::fs::read_to_string(&saved).unwrap()).unwrap();
    std::fs::remove_file(&saved).unwrap();

    // Three scenarios, each with slog, winston and the A/A copy of winston.
    let cells = run["cells"].as_array().unwrap();
    assert_eq!(cells.len(), 9);
    for cell in cells {
        let rounds = cell["rounds"].as_array().unwrap();
        assert_eq!(rounds.len(), 6, "{cell}");
        for round in rounds {
            let measurement = &round["outcome"]["Ok"];
            assert_eq!(measurement["records"], 2000, "{cell}");
            assert_eq!(measurement["os_writes"], 2000, "{cell}");
        }
    }
    for heading in [
        "FILE  ",
        "FILE-MT  ",
        "NULL  ",
        "A/A control",
        "winston: its delivered",
    ] {
        assert!(report.contains(heading), "no {heading:?} in {report}");
    }
}
