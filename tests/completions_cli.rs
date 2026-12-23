use std::process::Command;

#[test]
fn generates_completions_for_supported_shells() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["completions", shell])
            .output()
            .expect("CLI should launch");
        assert!(
            output.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let script = String::from_utf8(output.stdout).expect("completion output should be UTF-8");
        assert!(
            script.contains("soro-mutants"),
            "{shell} completion should mention the command"
        );
        assert!(script.len() > 100, "{shell} completion should not be empty");
    }
}

fn completion(shell: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", shell])
        .output()
        .expect("CLI should launch");
    assert!(
        output.status.success(),
        "{shell}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("completion output should be UTF-8")
}

#[test]
fn rejects_unsupported_completion_shell() {
    for shell in ["elvish", "cmd", "PowerShell-Core"] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["completions", shell])
            .output()
            .expect("CLI should launch");
        assert_eq!(output.status.code(), Some(2), "{shell} should be rejected");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid value"), "{stderr}");
        assert!(
            stderr.contains("powershell"),
            "possible values should list powershell: {stderr}"
        );
    }
}

#[test]
fn powershell_completion_registers_commands_and_options() {
    let script = completion("powershell");
    assert!(script.contains("Register-ArgumentCompleter"), "{script}");
    assert!(script.contains("cargo-soro-mutants"));
    for command in [
        "list",
        "test",
        "clean",
        "validate-corpus",
        "operators",
        "completions",
    ] {
        assert!(
            script.contains(&format!("'{command}'")),
            "PowerShell completion should offer the `{command}` command"
        );
    }
    for option in [
        "--operator",
        "--file",
        "--function",
        "--json",
        "--diagnostics",
        "--test-command",
    ] {
        assert!(
            script.contains(&format!("'{option}'")),
            "PowerShell completion should offer `{option}`"
        );
    }
    assert!(
        script.contains("AUTH-001"),
        "operator IDs should be completable"
    );
}

#[test]
fn powershell_completion_is_deterministic_and_does_not_alter_other_shells() {
    assert_eq!(completion("powershell"), completion("powershell"));
    for shell in ["bash", "zsh", "fish"] {
        let script = completion(shell);
        assert!(
            !script.contains("Register-ArgumentCompleter"),
            "{shell} output must not contain PowerShell-specific code"
        );
    }
}

#[test]
fn operator_completion_lists_operator_ids() {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", "bash"])
        .output()
        .expect("CLI should launch");
    assert!(output.status.success());
    let script = String::from_utf8_lossy(&output.stdout);
    assert!(script.contains("AUTH-001"));
    assert!(script.contains("TTL-003"));
}

#[test]
fn bash_path_completion_does_not_split_paths_with_spaces() {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", "bash"])
        .output()
        .expect("CLI should launch");
    assert!(output.status.success());
    let script = String::from_utf8(output.stdout).unwrap();

    assert!(script.contains("--file)"));
    assert!(script.contains("--changed-file)"));
    assert!(
        script.contains(r#"while IFS= read -r completion"#),
        "Bash file completions must read one completion per line"
    );
    assert!(
        script.contains(r#"COMPREPLY+=("$completion")"#),
        "Bash file completions must append each path as one array element"
    );
    assert!(
        !script.contains(r#"COMPREPLY=($(compgen -f "${cur}"))"#),
        "unquoted command substitution splits paths containing spaces"
    );
}
