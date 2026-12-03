#![allow(clippy::unwrap_used)]

use std::process::Command;

#[test]
fn inventory_checks_profile_and_data_dir_before_authentication() {
    let fixture = tempfile::tempdir().unwrap();
    let data_dir = fixture.path().join("unused-data-dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_oneup"));
    command.env_remove("ONEUP_CLIENT_ID").args([
        "org-check",
        "--tenant",
        "11112222-3333-4444-aaaa-abcdef123456",
        "inventory",
        "test-drive",
    ]);
    let missing_profile = command.output().unwrap();
    assert!(!missing_profile.status.success());
    assert!(String::from_utf8_lossy(&missing_profile.stderr).contains("inventory requires --profile and --user"));

    let custom_data_dir = command.arg("--data-dir").arg(&data_dir).output().unwrap();
    assert!(!custom_data_dir.status.success());
    assert!(String::from_utf8_lossy(&custom_data_dir.stderr).contains("org-check does not use a data folder"));
    assert!(!data_dir.exists());
}

#[test]
fn file_verification_requires_a_profile_before_authentication() {
    let output = Command::new(env!("CARGO_BIN_EXE_oneup"))
        .env_remove("ONEUP_CLIENT_ID")
        .args([
            "org-check",
            "--tenant",
            "11112222-3333-4444-aaaa-abcdef123456",
            "verify-file",
            "test-drive",
            "test-item",
            "--folder-id",
            "test-folder",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("verify-file requires --profile and --user"));
}

#[test]
fn office_launch_requires_the_expected_user_and_refuses_to_forget_sign_in() {
    let forget = ["--user", "aabbccdd-1234-5678-9abc-123456789abc", "--profile", "test-work", "--forget"];
    for options in [&[][..], &forget] {
        let output = Command::new(env!("CARGO_BIN_EXE_oneup"))
            .env_remove("ONEUP_CLIENT_ID")
            .args(["org-check", "--tenant", "11112222-3333-4444-aaaa-abcdef123456"])
            .args(options)
            .args(["office", "test-drive", "test-item", "--open-in", "desktop"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Opening an Office file requires --user"));
    }
}

#[test]
fn organizational_write_check_requires_a_bound_profile_and_separate_sign_in() {
    let sign_in = ["--user", "aabbccdd-1234-5678-9abc-123456789abc", "--profile", "lab", "--sign-in"];
    for (options, expected) in [
        (&[][..], "write-check requires --profile and --user"),
        (&sign_in[..], "Sign in to the lab profile in a separate command"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_oneup"))
            .env_remove("ONEUP_CLIENT_ID")
            .args(["org-check", "--tenant", "11112222-3333-4444-aaaa-abcdef123456"])
            .args(options)
            .args(["write-check", "--drive-id", "fixture", "--run"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn normal_work_login_cannot_switch_saved_account_and_logout_keeps_binding() {
    use oneup_app::organization::{self, Account};
    use oneup_app::setup::DirLock;

    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path().join("work");
    let account = Account {
        tenant: "01111111-1111-4111-8111-111111111111".parse().unwrap(),
        user: "02222222-2222-4222-8222-222222222222".parse().unwrap(),
        client: "03333333-3333-4333-8333-333333333333".into(),
    };
    {
        let _lock = DirLock::acquire(&dir).unwrap();
        organization::register(&dir, &account).unwrap();
    }
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oneup"));
        cmd.env_remove("ONEUP_CLIENT_ID").arg("--data-dir").arg(&dir);
        cmd
    };
    let wrong = cli()
        .args(["login", "--tenant", &account.tenant.to_string(), "--user", "04444444-4444-4444-8444-444444444444"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("Use a separate data folder"));
    let agent = Command::new(env!("CARGO_BIN_EXE_oneupd")).arg("--data-dir").arg(&dir).output().unwrap();
    assert!(!agent.status.success());
    assert!(String::from_utf8_lossy(&agent.stderr).contains("Choose the work sync folder with oneup sync --drive-id"));
    let logout = cli().arg("logout").output().unwrap();
    assert!(logout.status.success(), "{}", String::from_utf8_lossy(&logout.stderr));
    assert!(organization::read(&dir).unwrap().is_some_and(|saved| saved == account));
    assert!(!organization::signed_in(&dir));
}
