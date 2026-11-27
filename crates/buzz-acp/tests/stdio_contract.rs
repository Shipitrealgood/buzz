use std::process::Command;

#[test]
fn startup_and_failure_diagnostics_never_enter_acp_stdout() {
    let output = Command::new(env!("CARGO_BIN_EXE_buzz-acp"))
        .env("BUZZ_RELAY_URL", "ws://127.0.0.1:1")
        .env(
            "BUZZ_PRIVATE_KEY",
            "0000000000000000000000000000000000000000000000000000000000000001",
        )
        .env("BUZZ_AGENT_COMMAND", "/definitely/missing/buzz-agent")
        .env("RUST_LOG", "buzz_acp=info")
        .output()
        .expect("buzz-acp process should start");

    assert!(
        !output.status.success(),
        "unreachable relay must fail startup"
    );
    assert!(
        output.stdout.is_empty(),
        "ACP stdout contained diagnostics: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("buzz-acp starting:"),
        "missing startup INFO: {stderr}"
    );
    assert!(
        stderr.contains("Error:") || stderr.contains("error"),
        "missing failure diagnostic: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn models_reports_only_the_selected_models_native_thinking_levels() {
    use serde_json::{json, Value};
    let home = tempfile::tempdir().unwrap();
    let probe = |model: Option<&str>, mode: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz-acp"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "nostr.keyfile")
            .env("GIT_CONFIG_VALUE_0", "fixture")
            .env("TASK_AGENT_MODE", mode)
            .env("TASK_AGENT_LOG", home.path().join("wire"))
            .current_dir(home.path())
            .args([
                "models",
                "--json",
                "--agent-command",
                "python3",
                "--agent-args",
            ])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/task_agent.py"
            ));
        if let Some(id) = model {
            cmd.args(["--for-model", id]);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["thinkingModel"], json!(model));
        result["thinkingLevels"].clone()
    };
    assert_eq!(probe(None, "model-thinking"), json!([]));
    assert_eq!(
        probe(Some("old"), "model-thinking"),
        json!([{"value":"low","name":"Low"}])
    );
    assert_eq!(
        probe(Some("chosen"), "model-thinking"),
        json!([{"value":"deep","name":"Deep reasoning"}])
    );
    assert_eq!(probe(Some("chosen"), "no-switch-snapshot"), json!([]));
}
