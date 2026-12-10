// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use indoc::indoc;
use rumpelpod::CommandExt;

use crate::common::TestRepo;

fn hook_repo(remote: &str) -> TestRepo {
    let repo = TestRepo::new();
    for args in [
        vec!["branch", "-M", "test"],
        vec!["config", "rumpelpod.pod-name", "test"],
        vec!["remote", "add", "rumpelpod", remote],
    ] {
        Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .success()
            .expect("configure hook repository");
    }
    let hook = repo.path().join(".git/hooks/reference-transaction");
    fs::write(
        &hook,
        indoc! {r#"
            #!/bin/sh
            exec rumpel git-hook reference-transaction "$@"
        "#},
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo
}

fn commit(repo: &TestRepo) -> Output {
    let output = Command::new("git")
        .args(["commit", "--allow-empty", "-m", "offline work"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", "1")
        .current_dir(repo.path())
        .output()
        .expect("commit with automatic push");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "commit should survive: {stderr}");
    output
}

#[test]
fn gateway_hook_connection_refused_reports_delivery_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let repo = hook_repo(&format!("http://{address}/repo.git"));
    let output = commit(&repo);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Pod commit delivery failed:"), "{stderr}");
}

#[test]
fn gateway_hook_repository_errors_report_delivery_failure() {
    let missing = tempfile::tempdir().unwrap();
    let remote = missing.path().join("missing.git");
    let repo = hook_repo(remote.to_str().unwrap());
    let output = commit(&repo);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Pod commit delivery failed:"), "{stderr}");
}

#[test]
fn gateway_hook_lfs_new_branch_offline_reports_delivery_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let repo = hook_repo(&format!("http://{address}/repo.git"));
    for args in [
        vec!["lfs", "install", "--local"],
        vec!["lfs", "track", "*.bin"],
        vec!["update-ref", "refs/remotes/host/main", "HEAD"],
    ] {
        Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .success()
            .unwrap();
    }
    fs::write(repo.path().join("payload.bin"), "pending LFS content\n").unwrap();
    Command::new("git")
        .args(["add", ".gitattributes", "payload.bin"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let output = commit(&repo);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Pod commit delivery failed:"), "{stderr}");

    let output = Command::new("git")
        .args(["-c", "lfs.transfer.maxretries=0", "branch", "offline-lfs"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Pod commit delivery failed:"),
        "offline LFS push should be reported: {stderr}"
    );
}

#[test]
fn gateway_hook_offline_deletion_reports_delivery_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let repo = hook_repo(&format!("http://{address}/repo.git"));
    Command::new("git")
        .args(["branch", "doomed"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let output = Command::new("git")
        .args(["branch", "-D", "doomed"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Pod commit delivery failed:"), "{stderr}");
}

#[test]
fn gateway_hook_rejected_push_reports_delivery_failure() {
    let remote = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["init", "--bare"])
        .arg(remote.path())
        .success()
        .unwrap();
    let hook = remote.path().join("hooks/pre-receive");
    fs::write(
        &hook,
        indoc! {r#"
            #!/bin/sh
            echo "push rejected by repository policy" >&2
            exit 1
        "#},
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let repo = hook_repo(remote.path().to_str().unwrap());
    let output = commit(&repo);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Pod commit delivery failed:"), "{stderr}");

    let output = Command::new("git")
        .args(["push", "rumpelpod", "test"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "explicit push should fail");
    assert!(
        stderr.contains("push rejected by repository policy"),
        "{stderr}"
    );
    assert!(stderr.contains("pre-receive hook declined"), "{stderr}");
}

#[test]
fn gateway_receive_authorization_precedes_configured_user_hooks() {
    let repo = TestRepo::new();
    let home = crate::common::TestHome::new();
    let executor = crate::executor::ExecutorResources::setup(&home);
    let daemon = crate::common::TestDaemon::start(&home);
    crate::common::write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    crate::common::pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let remotes = crate::common::pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "git", "remote"])
        .success()
        .unwrap();
    let remotes = String::from_utf8(remotes).unwrap();
    let delivery = remotes
        .lines()
        .find(|remote| remote.starts_with("rumpelpod-client-"))
        .unwrap();

    // Disabling user hooks must not disable the server's authorization check.
    Command::new("git")
        .args(["config", "core.hooksPath", "/dev/null"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    for remote in ["rumpelpod", delivery] {
        let denied = crate::common::pod_command(&repo, &daemon)
            .args([
                "exec",
                "test",
                "--",
                "git",
                "push",
                remote,
                "HEAD:refs/rumpelpod/another-pod",
            ])
            .output()
            .unwrap();
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("cannot push"),
            "{}",
            String::from_utf8_lossy(&denied.stderr)
        );
    }

    let hooks = tempfile::tempdir().unwrap();
    let pre_log = hooks.path().join("pre-updates");
    let post_log = hooks.path().join("post-updates");
    let update_log = hooks.path().join("update-arguments");
    let post_update_log = hooks.path().join("post-update-arguments");
    let config_log = hooks.path().join("user-config");
    let commit_log = hooks.path().join("local-commit");
    let pre = indoc::formatdoc! {r#"
        #!/bin/sh
        cat > '{pre_log}'
        git config --get core.hooksPath > '{config_log}'
        exit 0
        # Installed by rumpelpod (host pre-receive)
        exec /missing/old-rumpel git-hook host-pre-receive "$@"
    "#, pre_log = pre_log.display(), config_log = config_log.display()};
    let post = indoc::formatdoc! {r#"
        #!/bin/sh
        # Installed by rumpelpod (host post-receive)
        /missing/old-rumpel git-hook host-post-receive --repo-path /old/repo || printf warning
        cat > '{post_log}'
        exit 0
    "#, post_log = post_log.display()};
    for (name, body) in [
        ("pre-receive", pre),
        ("post-receive", post),
        (
            "update",
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                update_log.display()
            ),
        ),
        (
            "post-update",
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                post_update_log.display()
            ),
        ),
        (
            "pre-commit",
            format!("#!/bin/sh\nprintf local > '{}'\n", commit_log.display()),
        ),
    ] {
        let path = hooks.path().join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Command::new("git")
        .args(["config", "core.hooksPath"])
        .arg(hooks.path())
        .current_dir(repo.path())
        .success()
        .unwrap();
    crate::common::pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "push",
            "rumpelpod",
            "HEAD:refs/rumpelpod/allowed@test",
        ])
        .success()
        .unwrap();
    let accepted = fs::read(&pre_log).unwrap();
    assert!(String::from_utf8_lossy(&accepted).contains("refs/rumpelpod/allowed@test"));
    assert_eq!(fs::read(&post_log).unwrap(), accepted);
    assert!(fs::read_to_string(&update_log)
        .unwrap()
        .starts_with("refs/rumpelpod/allowed@test\n"));
    assert_eq!(
        fs::read_to_string(&post_update_log).unwrap(),
        "refs/rumpelpod/allowed@test\n"
    );
    assert_eq!(
        fs::read_to_string(&config_log).unwrap().trim(),
        hooks.path().to_str().unwrap()
    );
    for name in ["pre-receive", "post-receive"] {
        assert!(!fs::read_to_string(hooks.path().join(name))
            .unwrap()
            .contains("/missing/old-rumpel"));
    }
    for remote in ["rumpelpod", delivery] {
        let denied = crate::common::pod_command(&repo, &daemon)
            .args([
                "exec",
                "test",
                "--",
                "git",
                "push",
                remote,
                "HEAD:refs/rumpelpod/another-pod",
            ])
            .output()
            .unwrap();
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("cannot push"));
        assert_eq!(
            fs::read(&pre_log).unwrap(),
            accepted,
            "user hook ran before authorization"
        );
    }
    let denied = crate::common::pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "push",
            "rumpelpod",
            "HEAD:refs/heads/from-pod",
        ])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(!Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/heads/from-pod"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());

    let rejecting = indoc! {r#"
        #!/bin/sh
        cat >/dev/null
        echo 'user policy rejected this push' >&2
        exit 1
    "#};
    fs::write(hooks.path().join("pre-receive"), rejecting).unwrap();
    let rejected = crate::common::pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "push",
            "rumpelpod",
            "HEAD:refs/rumpelpod/rejected@test",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("user policy rejected"));
    assert!(!Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            "refs/rumpelpod/rejected@test"
        ])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());
    Command::new("git")
        .args([
            "commit",
            "--allow-empty",
            "-m",
            "Local hooks stay configured",
        ])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(fs::read(&commit_log).unwrap(), b"local");
    let configured = Command::new("git")
        .args(["config", "--get", "core.hooksPath"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(configured).unwrap().trim(),
        hooks.path().to_str().unwrap()
    );
}
