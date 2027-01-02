use std::process::Command;

fn termweb_cmd(config_dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_termweb"));
    cmd.env("XDG_CONFIG_HOME", config_dir)
        .env_remove("TERMWEB_SEARCH");
    cmd
}

#[test]
fn version_flag_prints_package_version_and_exits_zero() {
    let cfg = tempfile::tempdir().unwrap();
    for flag in ["-V", "--version"] {
        let output = termweb_cmd(cfg.path()).arg(flag).output().unwrap();
        assert!(output.status.success(), "flag {flag} should succeed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout.trim(),
            format!("termweb {}", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn help_flag_prints_usage_and_options() {
    let cfg = tempfile::tempdir().unwrap();
    for flag in ["-h", "--help"] {
        let output = termweb_cmd(cfg.path()).arg(flag).output().unwrap();
        assert!(output.status.success(), "flag {flag} should succeed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("--video"));
        assert!(stdout.contains("--images"));
        assert!(stdout.contains("--js"));
        assert!(stdout.contains("--version"));
    }
}

#[test]
fn rejects_unknown_flags_and_missing_values() {
    let cfg = tempfile::tempdir().unwrap();

    for args in [
        &["--no-such-flag"][..],
        &["--video"][..],
        &["--video", "invalid"][..],
        &["--images"][..],
        &["--images", "invalid"][..],
    ] {
        let output = termweb_cmd(cfg.path()).args(args).output().unwrap();
        assert!(
            !output.status.success(),
            "args {args:?} should fail with non-zero status"
        );
        assert!(
            !output.stderr.is_empty(),
            "args {args:?} should write an error message to stderr"
        );
    }
}

#[test]
fn rejects_disallowed_url_scheme_before_entering_tui() {
    let cfg = tempfile::tempdir().unwrap();
    let output = termweb_cmd(cfg.path())
        .arg("file:///etc/passwd")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("file"));
}

#[test]
fn rejects_invalid_search_template_env_on_search_query() {
    let cfg = tempfile::tempdir().unwrap();
    let output = termweb_cmd(cfg.path())
        .env("TERMWEB_SEARCH", "https://example.com/search")
        .arg("rust")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("{}"));
}
