// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use indoc::{formatdoc, indoc};
use rumpelpod::config::load_json_config;
use rumpelpod::CommandExt;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::common::{
    create_commit, pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo,
    TEST_REPO_PATH, TEST_USER,
};
use crate::executor::{executor_mode, merge_config, ExecutorMode, ExecutorResources};

#[test]
fn workspace_clone_modes_control_baking_without_changing_startup_sync() {
    let repo = TestRepo::new();
    fs::write(repo.path().join("tracked.txt"), "available at startup\n").unwrap();
    Command::new("git")
        .args(["add", "tracked.txt"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    create_commit(repo.path(), "Provide content for startup fetch");
    let expected_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://example.invalid/project.git",
        ])
        .current_dir(repo.path())
        .success()
        .unwrap();

    // The entrypoint observes the image before rumpelpod initializes Git.
    // Keeping the context in .devcontainer also prevents the base build
    // from accidentally supplying the checkout under test.
    let devcontainer = repo.path().join(".devcontainer");
    fs::create_dir(&devcontainer).unwrap();
    fs::write(
        devcontainer.join("entrypoint.sh"),
        formatdoc! {r#"
            #!/bin/sh
            set -eu
            if test -e {TEST_REPO_PATH}/.git; then
                echo local > /tmp/baked-repo-mode
            else
                echo skip > /tmp/baked-repo-mode
            fi
            exec "$@"
        "#},
    )
    .unwrap();
    fs::write(
        devcontainer.join("Dockerfile"),
        formatdoc! {r#"
            FROM cgr.dev/chainguard/wolfi-base
            RUN apk add --no-cache git bash shadow
            RUN useradd -m -s /bin/bash {TEST_USER}
            RUN git config --system init.defaultBranch skip
            COPY entrypoint.sh /usr/local/bin/repo-state
            ENTRYPOINT ["sh", "/usr/local/bin/repo-state"]
            USER {TEST_USER}
        "#},
    )
    .unwrap();
    fs::write(
        devcontainer.join("devcontainer.json"),
        formatdoc! {r#"
            {{
                "build": {{"dockerfile": "Dockerfile", "context": "."}},
                "workspaceFolder": "{TEST_REPO_PATH}",
                "onCreateCommand": "test -f tracked.txt && git rev-parse HEAD > /tmp/lifecycle-head"
            }}
        "#},
    )
    .unwrap();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    // Changing just workspaceClone must not reuse a prepared image from the
    // other mode, while an omitted setting keeps the existing default.
    for (name, settings, baked_mode) in [
        ("default", json!({}), "local\n"),
        (
            "skip",
            json!({"build": {"workspaceClone": {"mode": "skip"}}}),
            "skip\n",
        ),
        (
            "local",
            json!({"build": {"workspaceClone": {"mode": "local"}}}),
            "local\n",
        ),
    ] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            merge_config(&executor.json, settings),
        )
        .unwrap();
        let output = pod_command(&repo, &daemon)
            .args([
                "enter",
                "--create",
                name,
                "--",
                "cat",
                "/tmp/baked-repo-mode",
            ])
            .success()
            .expect("launch pod with the selected clone mode");
        assert_eq!(String::from_utf8(output).unwrap(), baked_mode);

        let output = pod_command(&repo, &daemon)
            .args(["enter", name, "--", "cat", "/tmp/lifecycle-head"])
            .success()
            .unwrap();
        assert_eq!(output, expected_head);
        let output = pod_command(&repo, &daemon)
            .args(["enter", name, "--", "git", "remote", "get-url", "origin"])
            .success()
            .unwrap();
        assert_eq!(output, b"https://example.invalid/project.git\n");

        let rejected = pod_command(&repo, &daemon)
            .args([
                "enter",
                name,
                "--",
                "git",
                "commit",
                "--allow-empty",
                "-m",
                "Needs a description",
            ])
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("DESCRIPTION is not staged"));

        let output = pod_command(&repo, &daemon)
            .args([
                "enter", name, "--", "sh", "-c",
                "git commit --allow-empty --no-verify -m 'Publish pod work' >&2 && git rev-parse HEAD",
            ])
            .success()
            .unwrap();
        let published = Command::new("git")
            .args(["rev-parse", &format!("refs/rumpelpod/{name}")])
            .current_dir(repo.path())
            .success()
            .unwrap();
        assert_eq!(output, published, "startup-created repos must push commits");
    }
}

#[test]
fn workspace_clone_skip_reuses_baked_checkout() {
    let repo = TestRepo::new();
    fs::write(repo.path().join("cached.txt"), "preserve this checkout\n").unwrap();
    Command::new("git")
        .args(["add", "cached.txt"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    create_commit(repo.path(), "Provide a file with a baked timestamp");
    write_test_devcontainer(
        &repo,
        &format!("RUN touch -d @946684800 {TEST_REPO_PATH}/cached.txt"),
        "",
    );
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    fs::write(
        repo.path().join(".rumpelpod.json"),
        merge_config(
            &executor.json,
            json!({"build": {"workspaceClone": {"mode": "skip"}}}),
        ),
    )
    .unwrap();
    let output = pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "baked",
            "--",
            "stat",
            "-c",
            "%Y",
            "cached.txt",
        ])
        .success()
        .unwrap();
    assert_eq!(output, b"946684800\n");
}

#[test]
fn workspace_clone_skip_preserves_files_without_a_baked_checkout() {
    let repo = TestRepo::new();
    write_test_devcontainer(
        &repo,
        &formatdoc! {"
            RUN rm -rf {TEST_REPO_PATH} && \\
                mkdir -p {TEST_REPO_PATH}/build-cache && \\
                echo cached > {TEST_REPO_PATH}/build-cache/artifact
        "},
        "",
    );
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    fs::write(
        repo.path().join(".rumpelpod.json"),
        merge_config(
            &executor.json,
            json!({"build": {"workspaceClone": {"mode": "skip"}}}),
        ),
    )
    .unwrap();
    let output = pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "cached",
            "--",
            "cat",
            "build-cache/artifact",
        ])
        .success()
        .unwrap();
    assert_eq!(output, b"cached\n");
}

#[test]
fn workspace_clone_skip_fork_inherits_repository_setup() {
    let repo = TestRepo::new();
    Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://example.invalid/original.git",
        ])
        .current_dir(repo.path())
        .success()
        .unwrap();
    write_test_devcontainer(&repo, &format!("RUN rm -rf {TEST_REPO_PATH}"), "");

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    fs::write(
        repo.path().join(".rumpelpod.json"),
        merge_config(
            &executor.json,
            json!({
                "build": {"workspaceClone": {"mode": "skip"}},
                "merge": {"descriptionFile": "MERGE_MSG"}
            }),
        ),
    )
    .unwrap();
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "source", "--", "true"])
        .success()
        .unwrap();

    // A fork uses the source pod's setup, including after a server restart,
    // even if the host configuration has since changed.
    Command::new("git")
        .args([
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/changed.git",
        ])
        .current_dir(repo.path())
        .success()
        .unwrap();
    fs::write(
        repo.path().join(".rumpelpod.json"),
        merge_config(
            &executor.json,
            json!({
                "build": {"workspaceClone": {"mode": "skip"}},
                "merge": {"description": "off"}
            }),
        ),
    )
    .unwrap();
    match executor_mode() {
        ExecutorMode::Docker | ExecutorMode::Podman | ExecutorMode::Ssh => {
            pod_command(&repo, &daemon)
                .args(["stop", "source"])
                .success()
                .unwrap();
        }
        // Kubernetes has no stop operation; it still exercises the fork setup.
        ExecutorMode::K8s => {}
    }
    pod_command(&repo, &daemon)
        .args(["enter", "source", "--", "true"])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["fork", "source", "forked"])
        .success()
        .unwrap();

    let output = pod_command(&repo, &daemon)
        .args([
            "enter", "forked", "--", "git", "remote", "get-url", "origin",
        ])
        .success()
        .unwrap();
    assert_eq!(output, b"https://example.invalid/original.git\n");
    let rejected = pod_command(&repo, &daemon)
        .args([
            "enter",
            "forked",
            "--",
            "git",
            "commit",
            "--allow-empty",
            "-m",
            "Needs a description",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("MERGE_MSG is not staged"));
}

#[test]
fn workspace_clone_rejects_invalid_configuration() {
    let repo = TestRepo::new();
    for invalid in [
        "false",
        "true",
        "null",
        "\"skip\"",
        "{}",
        r#"{"mode":"remote","remote":"origin"}"#,
        r#"{"mode":"skpi"}"#,
        r#"{"mode":"skip","unexpected":true}"#,
    ] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            format!(r#"{{"build":{{"workspaceClone":{invalid}}}}}"#),
        )
        .unwrap();
        assert!(load_json_config(repo.path()).is_err(), "accepted {invalid}");
    }
    fs::write(
        repo.path().join(".rumpelpod.json"),
        indoc! {r#"{"build":{"workspaceClnoe":{"mode":"skip"}}}"#},
    )
    .unwrap();
    assert!(load_json_config(repo.path()).is_err());
}

#[test]
fn workspace_clone_exports_detached_worktree_and_alternates_without_private_metadata() {
    if !matches!(executor_mode(), ExecutorMode::Docker) {
        crate::executor::skip_test();
        return;
    }
    let upstream = TestRepo::new();
    let source = TestRepo::new_without_git();
    Command::new("git")
        .args(["clone", "--shared", "--template="])
        .arg(upstream.path())
        .arg(source.path())
        .success()
        .unwrap();
    assert!(source.path().join(".git/objects/info/alternates").exists());
    let linked = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["worktree", "add", "--detach"])
        .arg(linked.path())
        .current_dir(source.path())
        .success()
        .unwrap();
    let payload = b"snapshot LFS data\n";
    let oid = hex::encode(Sha256::digest(payload));
    fs::write(linked.path().join("marker.txt"), "detached worktree\n").unwrap();
    fs::write(
        linked.path().join("payload.bin"),
        formatdoc! {"
            version https://git-lfs.github.com/spec/v1
            oid sha256:{oid}
            size {size}
        ", size = payload.len()},
    )
    .unwrap();
    Command::new("git")
        .args(["add", "marker.txt", "payload.bin"])
        .current_dir(linked.path())
        .success()
        .unwrap();
    Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--no-verify",
            "-m",
            "Detached worktree content",
        ])
        .current_dir(linked.path())
        .success()
        .unwrap();
    let expected = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(linked.path())
        .success()
        .unwrap();
    let common = source.path().join(".git");
    rumpelpod::pod_metadata::client_identity(source.path(), false).unwrap();
    Command::new("git")
        .args([
            "config",
            "http.https://private.example/.extraHeader",
            "private-header",
        ])
        .current_dir(source.path())
        .success()
        .unwrap();
    let object = common
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    fs::write(object, payload).unwrap();
    let devcontainer = linked.path().join(".devcontainer");
    fs::create_dir(&devcontainer).unwrap();
    fs::write(
        devcontainer.join("Dockerfile"),
        indoc! {"
        FROM cgr.dev/chainguard/wolfi-base
        RUN apk add --no-cache git git-lfs
    "},
    )
    .unwrap();
    fs::write(
        devcontainer.join("devcontainer.json"),
        formatdoc! {r#"
        {{
            "build": {{"dockerfile": "Dockerfile", "context": "."}},
            "workspaceFolder": "{TEST_REPO_PATH}"
        }}
    "#},
    )
    .unwrap();

    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let docker = home.bin_dir().join("docker");
    let real_docker = fs::canonicalize(&docker).unwrap();
    let snapshot = home.path().join("snapshot");
    fs::remove_file(&docker).unwrap();
    // Inspect the actual CLI build input: runtime cloning alone would hide a
    // leak of private checkout metadata into the context sent to the engine.
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        set -eu
        for argument in "$@"; do
            if test -d "$argument/gateway-git" && ! test -e '{snapshot}'; then
                cp -a "$argument/gateway-git" '{snapshot}'
            fi
        done
        exec '{real_docker}' "$@"
    "#, snapshot=snapshot.display(), real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = TestDaemon::start(&home);
    let contents = pod_command(&source, &daemon)
        .current_dir(linked.path())
        .args(["enter", "--create", "snapshot", "--", "cat", "marker.txt"])
        .success()
        .unwrap();
    assert_eq!(contents, b"detached worktree\n");
    let captured = Command::new("git")
        .arg("--git-dir")
        .arg(&snapshot)
        .args(["rev-parse", "HEAD"])
        .success()
        .unwrap();
    assert_eq!(captured, expected);
    for private in [
        "commondir",
        "worktrees",
        "objects/info/alternates",
        "rumpelpod-client.json",
    ] {
        assert!(
            !snapshot.join(private).exists(),
            "snapshot retained {private}"
        );
    }
    let config = fs::read_to_string(snapshot.join("config")).unwrap();
    assert!(!config.contains("private-header"));
    assert!(!config.contains("snapshot-source"));
    assert!(!config.contains(source.path().to_str().unwrap()));
    let copied = snapshot
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    assert_eq!(fs::read(copied).unwrap(), payload);
    Command::new("git")
        .arg("--git-dir")
        .arg(&snapshot)
        .args(["fsck", "--full", "--no-reflogs"])
        .success()
        .unwrap();
}
