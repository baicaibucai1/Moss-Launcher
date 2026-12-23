use serde_json::Value;
use std::process::Command;

#[test]
fn install_commands_report_failed_preflight_as_one_json_document() {
    let root = std::env::temp_dir().join(format!("moss-preflight-{}", std::process::id()));
    assert!(!root.exists());
    for (args, count) in [
        (&["install", "--version", "bad/id"][..], 3),
        (
            &[
                "loader",
                "install",
                "--loader",
                "vanilla",
                "--minecraft",
                "bad/id",
            ][..],
            3,
        ),
        (
            &[
                "loader",
                "install",
                "--loader",
                "fabric",
                "--loader-version",
                "bad/id",
            ][..],
            4,
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
            .args(args)
            .arg("--json")
            .arg("--root")
            .arg(&root)
            .output()
            .expect("run isolated CLI");
        assert_eq!(output.status.code(), Some(1));
        let doc: Value = serde_json::from_slice(&output.stdout).expect("one JSON response");
        assert_eq!(doc["ok"], false);
        let steps = doc["task"]["runtimeSteps"]
            .as_array()
            .expect("runtime steps");
        assert_eq!(steps.len(), count);
        assert_eq!(steps[0]["id"], "detect");
        assert_eq!(steps[0]["status"], "failed");
        assert!(steps[1..].iter().all(|s| s["status"] == "skipped"));
        assert!(!root.exists());
    }
}
