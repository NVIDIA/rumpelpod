// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pods are created by a pinned older executable so these checks include
//! the runtime left inside the container, not only its database rows.

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::{formatdoc, indoc};
use rumpelpod::daemon::db::{self, PodProtocol};
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo, TEST_REPO_PATH,
    TEST_USER, TEST_USER_UID,
};
use crate::executor::{executor_mode, skip_test, ExecutorMode, ExecutorResources};

fn require_docker() -> bool {
    match executor_mode() {
        ExecutorMode::Docker => true,
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            false
        }
    }
}

fn legacy_binary() -> PathBuf {
    let directory = std::env::var_os("RUMPELPOD_TEST_LEGACY_BIN_DIR")
        .expect("cargo pipeline must supply the 0.16 runtime fixture");
    let binary = PathBuf::from(directory).join("rumpel");
    let version = Command::new(&binary).arg("--version").success().unwrap();
    let revision = std::env::var("RUMPELPOD_TEST_LEGACY_REVISION").unwrap();
    assert!(!revision.is_empty());
    assert!(String::from_utf8(version).unwrap().contains(&revision));
    binary
}

fn use_binary(home: &TestHome, binary: &Path) {
    let link = home.bin_dir().join("rumpel");
    fs::remove_file(&link).unwrap();
    symlink(binary, link).unwrap();
}

fn legacy_container(repo: &TestRepo, name: &str) -> String {
    let repo_path = fs::canonicalize(repo.path()).unwrap();
    let output = Command::new("docker")
        .args(["ps", "-aq", "--no-trunc", "--filter"])
        .arg(format!(
            "label=dev.rumpelpod.repo_path={}",
            repo_path.display()
        ))
        .args(["--filter", &format!("label=dev.rumpelpod.name={name}")])
        .success()
        .unwrap();
    let output = String::from_utf8(output).unwrap();
    let containers: Vec<_> = output.lines().collect();
    assert_eq!(
        containers.len(),
        1,
        "expected one legacy container: {output}"
    );
    containers[0].to_string()
}

fn docker_field(container: &str, template: &str) -> String {
    let output = Command::new("docker")
        .args(["inspect", "--format", template, container])
        .success()
        .unwrap();
    String::from_utf8(output).unwrap().trim().to_string()
}

fn runtime_fingerprint(repo: &TestRepo, daemon: &TestDaemon, pod: &str) -> Vec<u8> {
    pod_command(repo, daemon)
        .args([
            "enter",
            pod,
            "--",
            "sh",
            "-c",
            "set -eu; /opt/rumpelpod/bin/rumpel --version; sha256sum /opt/rumpelpod/bin/rumpel",
        ])
        .success()
        .unwrap()
}

fn shallow_boundaries(mut response: &[u8]) -> Vec<String> {
    let mut boundaries = Vec::new();
    while !response.is_empty() {
        let header = response.get(..4).expect("truncated Git packet header");
        let length = usize::from_str_radix(
            std::str::from_utf8(header).expect("Git packet length is not ASCII"),
            16,
        )
        .expect("invalid Git packet length");
        if length == 0 {
            break;
        }
        assert!(length >= 4, "unexpected Git protocol delimiter");
        let payload = response.get(4..length).expect("truncated Git packet");
        response = &response[length..];
        if let Some(oid) = payload.strip_prefix(b"shallow ") {
            // Git packet framing defines the boundary. A trailing LF is optional.
            let oid = oid.strip_suffix(b"\n").unwrap_or(oid);
            assert!(
                matches!(oid.len(), 40 | 64) && oid.iter().all(u8::is_ascii_hexdigit),
                "invalid shallow boundary object ID"
            );
            boundaries.push(std::str::from_utf8(oid).unwrap().to_string());
        } else {
            assert!(
                !payload.starts_with(b"ERR "),
                "Git rejected the shallow fetch request"
            );
        }
    }
    boundaries
}

fn protocol(home: &TestHome, repo: &TestRepo, pod: &str) -> PodProtocol {
    let database = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    db::get_pod(&database, &fs::canonicalize(repo.path()).unwrap(), pod)
        .unwrap()
        .unwrap()
        .protocol
}

fn assert_saved_work(repo: &TestRepo, daemon: &TestDaemon, pod: &str) {
    let dirty = pod_command(repo, daemon)
        .args(["enter", pod, "--", "cat", "dirty.txt"])
        .success()
        .unwrap();
    assert_eq!(dirty, b"legacy dirty work\n");
    let credentials = pod_command(repo, daemon)
        .args([
            "enter",
            pod,
            "--",
            "sh",
            "-c",
            "cat \"$HOME/.claude/.credentials.json\"",
        ])
        .success()
        .unwrap();
    assert_eq!(credentials, b"{\"legacyFixture\":\"keep\"}\n");
}

const SAVE_WORK: &str = indoc! {r#"
    set -eu
    printf '%s\n' 'legacy dirty work' > dirty.txt
    mkdir -p "$HOME/.claude"
    printf '%s\n' '{"legacyFixture":"keep"}' > "$HOME/.claude/.credentials.json"
"#};

#[test]
fn legacy_docker_running_and_stopped_pods_survive_host_upgrade() {
    if !require_docker() {
        return;
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), executor.json).unwrap();
    let current_binary = fs::read_link(home.bin_dir().join("rumpel")).unwrap();
    use_binary(&home, &legacy_binary());
    let mut old_daemon = TestDaemon::start(&home);
    let mut containers = Vec::new();
    let mut runtimes = Vec::new();
    for name in ["legacy-running", "legacy-stopped"] {
        pod_command(&repo, &old_daemon)
            .args(["enter", "--create", name, "--", "sh", "-c", SAVE_WORK])
            .success()
            .unwrap();
        containers.push(legacy_container(&repo, name));
        let runtime = runtime_fingerprint(&repo, &old_daemon, name);
        let revision = std::env::var("RUMPELPOD_TEST_LEGACY_REVISION").unwrap();
        assert!(String::from_utf8_lossy(&runtime).contains(&revision));
        runtimes.push(runtime);
    }
    pod_command(&repo, &old_daemon)
        .args(["stop", "--wait", "legacy-stopped"])
        .success()
        .unwrap();
    assert_eq!(docker_field(&containers[0], "{{.State.Running}}"), "true");
    assert_eq!(docker_field(&containers[1], "{{.State.Running}}"), "false");
    old_daemon.kill();
    drop(old_daemon);
    use_binary(&home, &current_binary);
    let mut daemon = TestDaemon::start(&home);

    let listed = pod_command(&repo, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let listed = String::from_utf8(listed).unwrap();
    assert!(listed.contains("legacy-running"));
    assert!(listed.contains("legacy-stopped"));
    assert_eq!(
        docker_field(&containers[1], "{{.State.Running}}"),
        "false",
        "discovery must not start a stopped legacy pod"
    );
    // The legacy HEAD compatibility view must not overwrite a real current
    // pod's shortcut with the same name in this checkout.
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "host-head",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "current pod work",
        ])
        .success()
        .unwrap();
    let current_tip = pod_command(&repo, &daemon)
        .args(["exec", "host-head", "--", "git", "rev-parse", "HEAD"])
        .success()
        .unwrap();
    Command::new("git")
        .args(["commit", "--allow-empty", "-m", "host after upgrade"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let branch = String::from_utf8(branch).unwrap().trim().to_string();
    let host_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let topic = Command::new("git")
        .args([
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "topic after host HEAD",
        ])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let topic = String::from_utf8(topic).unwrap().trim().to_string();
    Command::new("git")
        .args(["update-ref", "refs/heads/topic-after-head", &topic])
        .current_dir(repo.path())
        .success()
        .unwrap();
    for (index, name) in ["legacy-running", "legacy-stopped"].into_iter().enumerate() {
        assert_eq!(protocol(&home, &repo, name), PodProtocol::Legacy);
        assert_saved_work(&repo, &daemon, name);
        assert_eq!(runtime_fingerprint(&repo, &daemon, name), runtimes[index]);
        assert_eq!(legacy_container(&repo, name), containers[index]);
        pod_command(&repo, &daemon)
            .args(["enter", name, "--", "git", "fetch", "host"])
            .success()
            .unwrap();
        let fetched = pod_command(&repo, &daemon)
            .args([
                "enter",
                name,
                "--",
                "git",
                "rev-parse",
                &format!("host/{branch}"),
            ])
            .success()
            .unwrap();
        assert_eq!(fetched, host_head);
        let message = format!("pod after upgrade {name}");
        pod_command(&repo, &daemon)
            .args([
                "enter",
                name,
                "--",
                "git",
                "commit",
                "--no-verify",
                "--allow-empty",
                "-m",
                &message,
            ])
            .success()
            .unwrap();
        let delivered = Command::new("git")
            .args([
                "log",
                "-1",
                "--format=%s",
                &format!("refs/rumpelpod/{name}"),
            ])
            .current_dir(repo.path())
            .success()
            .unwrap();
        assert_eq!(String::from_utf8(delivered).unwrap().trim(), message);
    }
    let fork = pod_command(&repo, &daemon)
        .args(["fork", "legacy-running", "unsupported-fork"])
        .output()
        .unwrap();
    assert!(!fork.status.success());
    assert!(String::from_utf8_lossy(&fork.stderr).contains("0.16 runtime"));
    daemon.kill();
    drop(daemon);
    let daemon = TestDaemon::start(&home);
    assert_saved_work(&repo, &daemon, "legacy-running");
    assert_eq!(
        runtime_fingerprint(&repo, &daemon, "legacy-running"),
        runtimes[0]
    );
    let preserved = Command::new("git")
        .args(["rev-parse", "refs/rumpelpod/host-head"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(preserved, current_tip);

    // Shallow exclusions name refs instead of OIDs. Exercise that translation
    // through a gzip request while the real reserved-name ref points elsewhere.
    let database = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let record = db::get_pod(&database, repo.path(), "legacy-running")
        .unwrap()
        .unwrap();
    let mut endpoint = url::Url::parse(&daemon.llm_cache_proxy_url("anthropic")).unwrap();
    endpoint.set_path("/rumpelpod.git/git-upload-pack");
    let mut request = Vec::new();
    for line in [
        format!("want {topic} side-band-64k\n"),
        "deepen-not refs/rumpelpod/host-head\n".into(),
    ] {
        request.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    request.extend_from_slice(b"00000009done\n");
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&request).unwrap();
    let response = reqwest::blocking::Client::new()
        .post(endpoint)
        .bearer_auth(record.token)
        .header("Git-Protocol", "version=2")
        .header("Content-Type", "application/x-git-upload-pack-request")
        .header("Content-Encoding", "gzip")
        .body(gzip.finish().unwrap())
        .send()
        .unwrap();
    assert!(response.status().is_success());
    let response = response.bytes().unwrap();
    assert_eq!(shallow_boundaries(&response), vec![topic.clone()]);
    let preserved = Command::new("git")
        .args(["rev-parse", "refs/rumpelpod/host-head"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(preserved, current_tip);
    pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "host-head"])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "legacy-stopped"])
        .success()
        .unwrap();
    for name in ["legacy-running", "legacy-stopped"] {
        pod_command(&repo, &daemon)
            .args(["delete", "--force", "--wait", name])
            .success()
            .unwrap();
    }
}

#[test]
fn legacy_compose_keeps_project_and_container_through_host_upgrade() {
    if !require_docker() {
        return;
    }
    Command::new("docker")
        .args(["compose", "version"])
        .success()
        .unwrap();
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let directory = repo.path().join(".devcontainer");
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("Dockerfile"),
        formatdoc! {r#"
        FROM cgr.dev/chainguard/wolfi-base
        RUN apk add --no-cache git bash shadow coreutils openssh-client
        RUN useradd -m -u {TEST_USER_UID} -s /bin/bash {TEST_USER}
        USER root
    "#},
    )
    .unwrap();
    fs::write(
        directory.join("compose.yaml"),
        indoc! {r#"
        services:
          agent:
            build:
              context: ..
              dockerfile: .devcontainer/Dockerfile
            command: ["sleep", "infinity"]
            volumes: ["saved:/scratch"]
        volumes:
          saved: {}
    "#},
    )
    .unwrap();
    fs::write(
        directory.join("devcontainer.json"),
        formatdoc! {r#"
        {{
            "dockerComposeFile": "compose.yaml",
            "service": "agent",
            "workspaceFolder": "{TEST_REPO_PATH}",
            "containerUser": "{TEST_USER}"
        }}
    "#},
    )
    .unwrap();
    fs::write(repo.path().join(".rumpelpod.json"), executor.json).unwrap();
    let current_binary = fs::read_link(home.bin_dir().join("rumpel")).unwrap();
    use_binary(&home, &legacy_binary());
    let mut old_daemon = TestDaemon::start(&home);
    pod_command(&repo, &old_daemon)
        .args([
            "enter",
            "--create",
            "legacy-compose",
            "--",
            "sh",
            "-c",
            SAVE_WORK,
        ])
        .success()
        .unwrap();
    let container = legacy_container(&repo, "legacy-compose");
    let project_template = r#"{{index .Config.Labels "com.docker.compose.project"}}"#;
    let project = docker_field(&container, project_template);
    assert!(!project.is_empty());
    let runtime = runtime_fingerprint(&repo, &old_daemon, "legacy-compose");
    let revision = std::env::var("RUMPELPOD_TEST_LEGACY_REVISION").unwrap();
    assert!(String::from_utf8_lossy(&runtime).contains(&revision));
    old_daemon.kill();
    drop(old_daemon);
    use_binary(&home, &current_binary);
    let daemon = TestDaemon::start(&home);
    // Reconnect must use the stored Compose model, even if local files change.
    fs::write(directory.join("compose.yaml"), ":invalid:").unwrap();
    pod_command(&repo, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    assert_eq!(
        protocol(&home, &repo, "legacy-compose"),
        PodProtocol::Legacy
    );
    assert_saved_work(&repo, &daemon, "legacy-compose");
    assert_eq!(
        runtime_fingerprint(&repo, &daemon, "legacy-compose"),
        runtime
    );
    assert_eq!(legacy_container(&repo, "legacy-compose"), container);
    assert_eq!(docker_field(&container, project_template), project);
    let recreation = pod_command(&repo, &daemon)
        .args(["recreate", "legacy-compose"])
        .output()
        .unwrap();
    assert!(!recreation.status.success());
    assert!(String::from_utf8_lossy(&recreation.stderr).contains("container was left intact"));
    assert_eq!(docker_field(&container, "{{.State.Running}}"), "true");
    assert_saved_work(&repo, &daemon, "legacy-compose");
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "legacy-compose"])
        .success()
        .unwrap();
    assert_eq!(docker_field(&container, "{{.State.Running}}"), "false");
    assert_saved_work(&repo, &daemon, "legacy-compose");
    assert_eq!(
        runtime_fingerprint(&repo, &daemon, "legacy-compose"),
        runtime
    );
    assert_eq!(legacy_container(&repo, "legacy-compose"), container);
    assert_eq!(docker_field(&container, project_template), project);
    let deletion = pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "legacy-compose"])
        .output()
        .unwrap();
    assert!(!deletion.status.success());
    assert!(String::from_utf8_lossy(&deletion.stderr).contains("were retained"));
    let database = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    assert_eq!(
        db::get_pod(&database, repo.path(), "legacy-compose")
            .unwrap()
            .unwrap()
            .status,
        db::PodStatus::Deleting
    );
    let volume = format!("{project}_saved");
    Command::new("docker")
        .args(["volume", "inspect", &volume])
        .success()
        .unwrap();
    Command::new("docker")
        .args(["volume", "rm", &volume])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "legacy-compose"])
        .success()
        .unwrap();
    let removed = Command::new("docker")
        .args(["inspect", &container])
        .output()
        .unwrap();
    assert!(!removed.status.success());
}

#[test]
fn legacy_upgrade_preserves_submodule_git_and_lfs_delivery() {
    if !require_docker() {
        return;
    }
    let repo = TestRepo::new();
    let child = TestRepo::new();
    Command::new("git")
        .args(["-c", "protocol.file.allow=always", "submodule", "add"])
        .arg(child.path())
        .arg("nested")
        .current_dir(repo.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["commit", "-am", "Add submodule"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    write_test_devcontainer(&repo, "RUN apk add --no-cache git-lfs", "");
    fs::write(repo.path().join(".rumpelpod.json"), executor.json).unwrap();
    let current = fs::read_link(home.bin_dir().join("rumpel")).unwrap();
    use_binary(&home, &legacy_binary());
    let mut old = TestDaemon::start(&home);
    pod_command(&repo, &old)
        .args(["enter", "--create", "legacy", "--", "true"])
        .success()
        .unwrap();
    old.kill();
    drop(old);
    use_binary(&home, &current);
    let daemon = TestDaemon::start(&home);
    let committed = pod_command(&repo, &daemon)
        .args([
            "enter",
            "legacy",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        cd nested
        git config user.name Test
        git config user.email test@example.com
        git lfs install --local
        git lfs track '*.bin'
        printf 'payload after upgrade\n' > payload.bin
        git add .gitattributes payload.bin
        git commit -m 'LFS from old runtime'
    "#},
        ])
        .output()
        .unwrap();
    assert!(
        committed.status.success(),
        "{}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let nested = repo.path().join("nested");
    let tip = Command::new("git")
        .args(["show", "refs/rumpelpod/legacy@legacy:payload.bin"])
        .current_dir(&nested)
        .output()
        .unwrap();
    assert!(
        tip.status.success(),
        "commit stdout: {}\ncommit stderr: {}\nref error: {}",
        String::from_utf8_lossy(&committed.stdout),
        String::from_utf8_lossy(&committed.stderr),
        String::from_utf8_lossy(&tip.stderr)
    );
    let pointer = String::from_utf8(tip.stdout).unwrap();
    let oid = pointer
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .unwrap();
    let git_dir = rumpelpod::gateway::resolve_git_dir(&nested).unwrap();
    let object = git_dir
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid);
    assert_eq!(fs::read(object).unwrap(), b"payload after upgrade\n");
    Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "Host submodule update",
        ])
        .current_dir(&nested)
        .success()
        .unwrap();
    let expected = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&nested)
        .success()
        .unwrap();
    let fetched = pod_command(&repo, &daemon)
        .args([
            "enter",
            "legacy",
            "--",
            "sh",
            "-c",
            "cd nested && git fetch host && git rev-parse host/HEAD",
        ])
        .success()
        .unwrap();
    assert_eq!(fetched, expected);
    let payload = pod_command(&repo, &daemon)
        .args([
            "enter",
            "legacy",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        cd nested
        rm -rf "$(git rev-parse --git-path lfs/objects)"
        git lfs fetch host >/dev/null
        git show HEAD:payload.bin | git lfs smudge
    "#},
        ])
        .success()
        .unwrap();
    assert_eq!(payload, b"payload after upgrade\n");
    pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "legacy"])
        .success()
        .unwrap();
}

#[test]
fn legacy_upgrade_never_controls_a_reused_container_name() {
    if !require_docker() {
        return;
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), executor.json).unwrap();
    let current = fs::read_link(home.bin_dir().join("rumpel")).unwrap();
    use_binary(&home, &legacy_binary());
    let mut old = TestDaemon::start(&home);
    pod_command(&repo, &old)
        .args(["enter", "--create", "legacy", "--", "sh", "-c", SAVE_WORK])
        .success()
        .unwrap();
    let container = legacy_container(&repo, "legacy");
    let name = docker_field(&container, "{{.Name}}")
        .trim_start_matches('/')
        .to_string();
    let image = docker_field(&container, "{{.Config.Image}}");
    old.kill();
    drop(old);
    Command::new("docker")
        .args(["rename", &container, &format!("{name}-saved")])
        .success()
        .unwrap();
    let replacement = Command::new("docker")
        .args([
            "run",
            "-d",
            "--name",
            &name,
            "--entrypoint",
            "sleep",
            &image,
            "infinity",
        ])
        .success()
        .unwrap();
    let replacement = String::from_utf8(replacement).unwrap().trim().to_string();
    use_binary(&home, &current);
    let daemon = TestDaemon::start(&home);
    let entry = pod_command(&repo, &daemon)
        .args(["enter", "legacy", "--", "true"])
        .output()
        .unwrap();
    assert!(!entry.status.success());
    assert!(String::from_utf8_lossy(&entry.stderr).contains("creation"));
    assert_eq!(docker_field(&container, "{{.State.Running}}"), "true");
    assert_eq!(docker_field(&replacement, "{{.State.Running}}"), "true");
    pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "legacy"])
        .success()
        .unwrap();
    assert!(!Command::new("docker")
        .args(["inspect", &container])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(docker_field(&replacement, "{{.State.Running}}"), "true");
    Command::new("docker")
        .args(["rm", "-f", "-v", &replacement])
        .success()
        .unwrap();
}
