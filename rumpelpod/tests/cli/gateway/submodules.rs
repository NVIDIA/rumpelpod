// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use indoc::indoc;
use rumpelpod::CommandExt;

use super::get_pod_ref_commit;
use crate::common::{
    create_commit, pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo,
};
use crate::executor::{self, ExecutorResources};

/// Create a parent TestRepo that contains a git submodule pointing to
/// a second TestRepo.  Returns (parent, child_name) where child_name
/// is the submodule name/path.
fn create_test_repo_with_submodule() -> (TestRepo, TestRepo, String) {
    let child = TestRepo::new();
    create_commit(child.path(), "Child initial");

    let parent = TestRepo::new();

    let child_name = "child-sub";

    // Add the child repo as a submodule of the parent.
    // -c protocol.file.allow=always: needed because newer git versions
    // block file:// transport by default for security.
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &child.path().to_string_lossy(),
            child_name,
        ])
        .current_dir(parent.path())
        .success()
        .expect("git submodule add failed");

    Command::new("git")
        .args(["commit", "-m", "Add submodule"])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .current_dir(parent.path())
        .success()
        .expect("git commit (submodule add) failed");

    (parent, child, child_name.to_string())
}

#[test]
fn submodule_pod_commit_syncs_to_host() {
    let (parent, _child, sub_name) = create_test_repo_with_submodule();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "sub-commit-test";

    // Launch pod
    pod_command(&parent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit inside the pod's submodule
    let commit_script = format!(
        "cd {sub_name} && \
         git config user.email test@example.com && \
         git config user.name TestUser && \
         git commit --allow-empty -m 'Pod submodule commit'"
    );
    pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "sh",
            "-c",
            &commit_script,
        ])
        .success()
        .expect("Failed to create commit in pod submodule");

    // Get the commit hash from the pod's submodule
    let pod_sub_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &sub_name,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("Failed to get pod submodule commit");
    let pod_sub_commit = String::from_utf8_lossy(&pod_sub_commit).trim().to_string();

    // Pod refs land directly in the submodule's git directory.
    let sub_workdir = parent.path().join(&sub_name);
    let sub_git_dir =
        rumpelpod::gateway::resolve_git_dir(&sub_workdir).expect("resolving submodule git dir");

    let expected_ref = format!("refs/rumpelpod/{pod_name}@{pod_name}");
    let sub_commit = get_pod_ref_commit(&sub_git_dir, &expected_ref);
    assert_eq!(
        sub_commit,
        Some(pod_sub_commit),
        "Submodule should have ref '{expected_ref}' with pod's commit"
    );
}

#[test]
fn submodule_host_update_visible_in_pod() {
    let (parent, _child, sub_name) = create_test_repo_with_submodule();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "sub-fetch-test";

    // Launch pod
    pod_command(&parent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit in the host's submodule.
    // Submodule worktrees do not inherit the parent repo's local git
    // config, so set identity via env vars for portability.
    let host_sub_path = parent.path().join(&sub_name);
    Command::new("git")
        .args(["commit", "--allow-empty", "-m", "Host submodule update"])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(&host_sub_path)
        .success()
        .expect("Failed to commit in host submodule");

    let host_sub_commit: String = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&host_sub_path)
        .success()
        .expect("Failed to get host submodule commit")
        .try_into()
        .unwrap();
    let host_sub_commit = host_sub_commit.trim().to_string();

    // Fetch host refs inside the pod's submodule
    pod_command(&parent, &daemon)
        .args([
            "enter", pod_name, "--", "git", "-C", &sub_name, "fetch", "host",
        ])
        .success()
        .expect("Failed to fetch host in pod submodule");

    // The pod should see the new commit via host/HEAD
    let fetched_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &sub_name,
            "rev-parse",
            "host/HEAD",
        ])
        .success()
        .expect("Failed to get host/HEAD in pod submodule");
    let fetched_commit = String::from_utf8_lossy(&fetched_commit).trim().to_string();

    assert_eq!(
        fetched_commit, host_sub_commit,
        "Pod should see the host submodule commit via host/HEAD"
    );
}

#[test]
fn submodule_pod_commit_mirrored_to_host() {
    let (parent, _child, sub_name) = create_test_repo_with_submodule();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "sub-mirror-test";

    // Launch pod
    pod_command(&parent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit in the pod's submodule
    let commit_script = format!(
        "cd {sub_name} && \
         git config user.email test@example.com && \
         git config user.name TestUser && \
         git commit --allow-empty -m 'Mirror test commit'"
    );
    pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "sh",
            "-c",
            &commit_script,
        ])
        .success()
        .expect("Failed to create commit in pod submodule");

    let pod_sub_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &sub_name,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("Failed to get pod submodule commit");
    let pod_sub_commit = String::from_utf8_lossy(&pod_sub_commit).trim().to_string();

    // The host submodule should have the pod's commit at refs/rumpelpod/.
    let host_sub_path = parent.path().join(&sub_name);
    let expected_ref = format!("refs/rumpelpod/{pod_name}@{pod_name}");

    let pod_ref_commit = get_pod_ref_commit(&host_sub_path, &expected_ref);
    assert_eq!(
        pod_ref_commit,
        Some(pod_sub_commit),
        "Host submodule should have ref '{expected_ref}' with pod's commit"
    );
}

/// Create a parent TestRepo that contains a git submodule whose path lives
/// inside a subdirectory (e.g. "libs/child-sub").  The subdirectory itself is
/// NOT a submodule -- just a regular directory that happens to be part of the
/// submodule path.  This exercises the case where `displaypath` (and `name`)
/// contain a slash without actually being a nested submodule.
/// Returns (parent, child, submodule_name).
fn create_test_repo_with_subdir_submodule() -> (TestRepo, TestRepo, String) {
    let child = TestRepo::new();
    create_commit(child.path(), "Child initial");

    let parent = TestRepo::new();

    let sub_name = "libs/child-sub";

    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &child.path().to_string_lossy(),
            sub_name,
        ])
        .current_dir(parent.path())
        .success()
        .expect("git submodule add failed");

    Command::new("git")
        .args(["commit", "-m", "Add submodule in subdirectory"])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .current_dir(parent.path())
        .success()
        .expect("git commit (submodule add) failed");

    (parent, child, sub_name.to_string())
}

#[test]
fn subdir_submodule_pod_commit_syncs_to_host() {
    let (parent, _child, sub_name) = create_test_repo_with_subdir_submodule();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "subdir-commit-test";

    // Launch pod
    pod_command(&parent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit inside the pod's submodule
    let commit_script = format!(
        "cd {sub_name} && \
         git config user.email test@example.com && \
         git config user.name TestUser && \
         git commit --allow-empty -m 'Pod subdir submodule commit'"
    );
    pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "sh",
            "-c",
            &commit_script,
        ])
        .success()
        .expect("Failed to create commit in pod subdir submodule");

    // Get the commit hash from the pod's submodule
    let pod_sub_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &sub_name,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("Failed to get pod subdir submodule commit");
    let pod_sub_commit = String::from_utf8_lossy(&pod_sub_commit).trim().to_string();

    // Pod refs land directly in the submodule's git directory.
    let sub_workdir = parent.path().join("libs").join("child-sub");
    let sub_git_dir =
        rumpelpod::gateway::resolve_git_dir(&sub_workdir).expect("resolving submodule git dir");

    let expected_ref = format!("refs/rumpelpod/{pod_name}@{pod_name}");
    let sub_commit = get_pod_ref_commit(&sub_git_dir, &expected_ref);
    assert_eq!(
        sub_commit,
        Some(pod_sub_commit),
        "Submodule should have ref '{expected_ref}' with pod's commit"
    );
}

/// Create a three-level hierarchy: grandparent -> outer-sub -> inner=sub.
/// Returns (grandparent, outer_child, inner_child, outer_name, inner_displaypath).
fn create_test_repo_with_nested_submodules() -> (TestRepo, TestRepo, TestRepo, String, String) {
    let inner = TestRepo::new();
    create_commit(inner.path(), "Inner initial");

    let outer = TestRepo::new();

    let inner_name = "inner=sub";
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &inner.path().to_string_lossy(),
            inner_name,
        ])
        .current_dir(outer.path())
        .success()
        .expect("git submodule add (inner) failed");
    Command::new("git")
        .args(["commit", "-m", "Add inner submodule"])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .current_dir(outer.path())
        .success()
        .expect("git commit (inner submodule) failed");

    let grandparent = TestRepo::new();

    let outer_name = "outer-sub";
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &outer.path().to_string_lossy(),
            outer_name,
        ])
        .current_dir(grandparent.path())
        .success()
        .expect("git submodule add (outer) failed");
    Command::new("git")
        .args(["commit", "-m", "Add outer submodule"])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .current_dir(grandparent.path())
        .success()
        .expect("git commit (outer submodule) failed");

    let inner_displaypath = format!("{}/{}", outer_name, inner_name);
    (
        grandparent,
        outer,
        inner,
        outer_name.to_string(),
        inner_displaypath,
    )
}

#[test]
fn nested_submodule_gateway_credentials_are_scoped() {
    let (parent, _child, _grandchild, child_name, grandchild_name) =
        create_test_repo_with_nested_submodules();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let script = indoc! {r#"
        set -eu
        for repo in . "$1" "$2"; do
            (
                cd "$repo"
                host=$(git remote get-url host)
                pod=$(git remote get-url rumpelpod)
                test "$host" = "$pod"
                header=$(git config --get-urlmatch http.extraHeader "$host")
                case "$header" in
                    'Authorization: Bearer '*) ;;
                    *) echo 'missing gateway credential' >&2; exit 1 ;;
                esac
                for url in https://example.invalid/unrelated.git "${host}-other"; do
                    if git config --get-urlmatch http.extraHeader "$url" >/dev/null; then
                        echo 'credential matches unrelated URL' >&2
                        exit 1
                    fi
                done
                git fetch host
                git fetch rumpelpod
            )
        done
    "#};
    pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            "nested-auth-scope",
            "--",
            "sh",
            "-c",
            script,
            "sh",
            &child_name,
            &grandchild_name,
        ])
        .success()
        .expect("nested submodules must authenticate only to their own gateway URLs");
}

#[test]
fn nested_submodule_pod_commit_syncs_to_host() {
    let (grandparent, _outer, _inner, _outer_name, inner_displaypath) =
        create_test_repo_with_nested_submodules();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&grandparent, "", "");
    fs::write(grandparent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "nested-commit-test";

    // Launch pod
    pod_command(&grandparent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit inside the pod's nested (inner) submodule
    let commit_script = format!(
        "cd {inner_displaypath} && \
         git config user.email test@example.com && \
         git config user.name TestUser && \
         git commit --allow-empty -m 'Pod nested submodule commit'"
    );
    pod_command(&grandparent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "sh",
            "-c",
            &commit_script,
        ])
        .success()
        .expect("Failed to create commit in pod nested submodule");

    // Get the commit hash from the pod's nested submodule
    let pod_commit = pod_command(&grandparent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &inner_displaypath,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("Failed to get pod nested submodule commit");
    let pod_commit = String::from_utf8_lossy(&pod_commit).trim().to_string();

    // Pod refs land directly in the nested submodule's git directory.
    let inner_workdir = grandparent.path().join(&inner_displaypath);
    let inner_git_dir = rumpelpod::gateway::resolve_git_dir(&inner_workdir)
        .expect("resolving nested submodule git dir");

    let expected_ref = format!("refs/rumpelpod/{pod_name}@{pod_name}");
    let inner_commit = get_pod_ref_commit(&inner_git_dir, &expected_ref);
    assert_eq!(
        inner_commit,
        Some(pod_commit),
        "Nested submodule should have ref '{expected_ref}' with pod's commit"
    );
}

#[test]
fn nested_submodule_host_update_visible_in_pod() {
    let (grandparent, _outer, _inner, _outer_name, inner_displaypath) =
        create_test_repo_with_nested_submodules();

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&grandparent, "", "");
    fs::write(grandparent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "nested-fetch-test";

    // Launch pod
    pod_command(&grandparent, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("Failed to run rumpel enter");

    // Create a commit in the host's nested submodule
    let host_inner_path = grandparent.path().join(&inner_displaypath);
    Command::new("git")
        .args([
            "commit",
            "--allow-empty",
            "-m",
            "Host nested submodule update",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(&host_inner_path)
        .success()
        .expect("Failed to commit in host nested submodule");

    let host_inner_commit: String = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&host_inner_path)
        .success()
        .expect("Failed to get host nested submodule commit")
        .try_into()
        .unwrap();
    let host_inner_commit = host_inner_commit.trim().to_string();

    // Fetch host refs inside the pod's nested submodule
    pod_command(&grandparent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &inner_displaypath,
            "fetch",
            "host",
        ])
        .success()
        .expect("Failed to fetch host in pod nested submodule");

    // The pod should see the new commit via host/HEAD
    let fetched_commit = pod_command(&grandparent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &inner_displaypath,
            "rev-parse",
            "host/HEAD",
        ])
        .success()
        .expect("Failed to get host/HEAD in pod nested submodule");
    let fetched_commit = String::from_utf8_lossy(&fetched_commit).trim().to_string();

    assert_eq!(
        fetched_commit, host_inner_commit,
        "Pod should see the host nested submodule commit via host/HEAD"
    );
}

#[test]
fn uninitialized_submodule_keeps_parent_remotes_after_restart() {
    // Restarting the daemon replaces the tunnel, which triggers the
    // gateway URL refresh in the pod.  Only the Docker exec tunnel
    // dies together with the daemon.
    if !matches!(executor::executor_mode(), executor::ExecutorMode::Docker) {
        executor::skip_test();
        return;
    }

    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let mut daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "uninit-sub-refresh";

    pod_command(&repo, &daemon)
        .args(["enter", "--create", pod_name, "--", "echo", "setup"])
        .success()
        .expect("initial enter failed");

    // A .gitmodules entry whose submodule was never initialized, as
    // after switching to a branch that adds a submodule: the worktree
    // only contains an empty placeholder directory.  Git commands run
    // in the placeholder resolve to the parent repo, so the gateway
    // refresh must skip the entry or it corrupts the parent remotes.
    let add_entry = indoc! {r#"
        set -eu
        printf '[submodule "vendor"]\n\tpath = vendor\n\turl = https://example.invalid/vendor.git\n' > .gitmodules
        mkdir vendor
        git update-index --add --cacheinfo "160000,$(git rev-parse HEAD),vendor"
    "#};
    pod_command(&repo, &daemon)
        .args(["enter", "--create", pod_name, "--", "sh", "-c", add_entry])
        .success()
        .expect("adding uninitialized submodule entry failed");

    daemon.kill();
    let daemon = TestDaemon::start(&home);

    let url = pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "config",
            "--get",
            "remote.rumpelpod.url",
        ])
        .success()
        .expect("reading rumpelpod remote failed");
    let url = String::from_utf8_lossy(&url).trim().to_string();
    assert!(
        !url.contains("/submodules/"),
        "parent rumpelpod remote was rewritten to submodule URL: {url}"
    );

    let push_script = indoc! {r#"
        set -eu
        git commit --no-verify --allow-empty -m "post restart push"
        GIT_HTTP_LOW_SPEED_LIMIT=1 \
        GIT_HTTP_LOW_SPEED_TIME=3 \
        git push rumpelpod --force --quiet
    "#};
    pod_command(&repo, &daemon)
        .args(["enter", "--create", pod_name, "--", "sh", "-c", push_script])
        .success()
        .expect("git push rumpelpod should work after daemon restart");
}

#[test]
fn stale_gitmodules_entry_does_not_break_setup() {
    let (parent, _child, sub_name) = create_test_repo_with_submodule();

    // Removing a submodule from the tree can leave its .gitmodules
    // section behind.  Git ignores such an entry, but `git submodule
    // init <path>` fails on it, which used to abort the pod setup.
    let gitmodules_path = parent.path().join(".gitmodules");
    let mut gitmodules = fs::read_to_string(&gitmodules_path).unwrap();
    gitmodules.push_str(indoc! {r#"
        [submodule "removed"]
            path = removed
            url = https://example.invalid/removed.git
        [submodule "replaced"]
            path = replaced
            url = https://example.invalid/replaced.git
    "#});
    fs::write(&gitmodules_path, gitmodules).unwrap();
    // A tracked path still needs a gitlink, not just any index entry.
    fs::write(parent.path().join("replaced"), "ordinary file\n").unwrap();
    Command::new("git")
        .args(["add", ".gitmodules", "replaced"])
        .current_dir(parent.path())
        .success()
        .expect("staging stale submodule entries failed");
    Command::new("git")
        .args(["commit", "-m", "Leave stale .gitmodules entries"])
        .current_dir(parent.path())
        .success()
        .expect("git commit (stale .gitmodules entry) failed");

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let pod_name = "stale-gitmodules";

    // The real submodule next to the stale entry must still be cloned.
    // Without a clone, git would resolve HEAD to the parent repo.
    let pod_sub_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            pod_name,
            "--",
            "git",
            "-C",
            &sub_name,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("rumpel enter failed with a stale .gitmodules entry");
    let pod_sub_commit = String::from_utf8_lossy(&pod_sub_commit).trim().to_string();

    let child_commit = Command::new("git")
        .args(["rev-parse", &format!("HEAD:{sub_name}")])
        .current_dir(parent.path())
        .success()
        .expect("reading the parent's recorded submodule commit failed");
    let child_commit = String::from_utf8_lossy(&child_commit).trim().to_string();

    assert_eq!(
        pod_sub_commit, child_commit,
        "Pod should check out the submodule at the commit recorded by the parent"
    );
}

#[test]
fn nested_stale_gitmodules_entry_does_not_break_setup() {
    let (parent, _child, _grandchild, child_name, grandchild_name) =
        create_test_repo_with_nested_submodules();
    let child_path = parent.path().join(&child_name);
    let gitmodules_path = child_path.join(".gitmodules");
    let mut gitmodules = fs::read_to_string(&gitmodules_path).unwrap();
    gitmodules.push_str(indoc! {r#"
        [submodule "removed"]
            path = removed
            url = https://example.invalid/removed.git
    "#});
    fs::write(&gitmodules_path, gitmodules).unwrap();
    Command::new("git")
        .args(["commit", "-m", "Leave a nested stale entry", ".gitmodules"])
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(&child_path)
        .success()
        .expect("committing the nested stale entry failed");
    Command::new("git")
        .args(["commit", "-m", "Record the stale nested entry", &child_name])
        .current_dir(parent.path())
        .success()
        .expect("recording the child commit failed");

    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Filtering only the top-level .gitmodules would still abort while
    // cloning this child, before its valid nested submodule is usable.
    let pod_commit = pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            "nested-stale-gitmodules",
            "--",
            "git",
            "-C",
            &grandchild_name,
            "rev-parse",
            "HEAD",
        ])
        .success()
        .expect("rumpel enter failed with a nested stale entry");
    let nested_path = grandchild_name
        .strip_prefix(&format!("{child_name}/"))
        .unwrap();
    let recorded_commit = Command::new("git")
        .args(["rev-parse", &format!("HEAD:{nested_path}")])
        .current_dir(&child_path)
        .success()
        .expect("reading the recorded nested submodule commit failed");
    assert_eq!(
        String::from_utf8_lossy(&pod_commit).trim(),
        String::from_utf8_lossy(&recorded_commit).trim(),
        "the valid nested submodule must still be checked out"
    );
}

#[test]
fn submodule_repository_endpoints_preserve_protocol_named_paths() {
    match executor::executor_mode() {
        executor::ExecutorMode::Docker => {}
        executor::ExecutorMode::Podman
        | executor::ExecutorMode::Ssh
        | executor::ExecutorMode::K8s => {
            executor::skip_test();
            return;
        }
    }
    let a = TestRepo::new();
    let b = TestRepo::new();
    let paths = [
        "a/b",
        "a/delivery/b",
        "a/rumpelpod.git/b",
        "a/info/b",
        "delivery",
        "rumpelpod.git",
        "with space",
        "with#fragment",
        "with%percent",
    ];
    let mut sources = Vec::new();
    for path in paths {
        let source = TestRepo::new();
        fs::write(source.path().join("marker.txt"), format!("{path}\n")).unwrap();
        fs::write(
            source.path().join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        Command::new("git")
            .args(["add", "marker.txt", ".gitattributes"])
            .current_dir(source.path())
            .success()
            .unwrap();
        create_commit(source.path(), &format!("Source repository {path}"));
        Command::new("git")
            .args(["-c", "protocol.file.allow=always", "submodule", "add"])
            .arg(source.path())
            .arg(path)
            .current_dir(a.path())
            .success()
            .unwrap();
        sources.push(source);
    }
    create_commit(
        a.path(),
        "Add repositories with protocol names in their paths",
    );
    Command::new("git")
        .arg("fetch")
        .arg(a.path())
        .arg("HEAD")
        .current_dir(b.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["reset", "--hard", "FETCH_HEAD"])
        .current_dir(b.path())
        .success()
        .unwrap();
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .current_dir(b.path())
        .success()
        .unwrap();

    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let _executor = ExecutorResources::setup(&a_home);
    b_home.link_local_bin("docker");
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "RUN apk add --no-cache git-lfs", "");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    // Enter can finish before the initial delivery has released its locks.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match pod_command(&b, &b_daemon)
            .args(["list", "--sync"])
            .success()
        {
            Ok(_) => break,
            Err(error)
                if error.to_string().contains("is busy. Retry sync.")
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => panic!("syncing the submodule bindings: {error:#}"),
        }
    }
    let root_head = pod_command(&a, &a_daemon)
        .args(["exec", "test", "--", "git", "rev-parse", "HEAD"])
        .success()
        .unwrap();
    let root_head = String::from_utf8(root_head).unwrap().trim().to_string();

    for path in paths {
        let marker = pod_command(&b, &b_daemon)
            .args([
                "exec",
                "test",
                "--",
                "git",
                "-C",
                path,
                "show",
                "host/HEAD:marker.txt",
            ])
            .success()
            .unwrap();
        assert_eq!(marker, format!("{path}\n").as_bytes());
        pod_command(&b, &b_daemon)
            .args([
                "exec",
                "test",
                "--",
                "sh",
                "-c",
                indoc! {r#"
                set -eu
                cd "$1"
                git config user.name Test
                git config user.email test@example.com
                git lfs install --local
                printf '%s\n' "$1" > payload.bin
                git add payload.bin
                git commit --no-verify -m "Delivery to $1"
            "#},
                "sh",
                path,
            ])
            .success()
            .unwrap();
        let head = pod_command(&b, &b_daemon)
            .args(["exec", "test", "--", "git", "-C", path, "rev-parse", "HEAD"])
            .success()
            .unwrap();
        let head = String::from_utf8(head).unwrap().trim().to_string();
        for checkout in [&a, &b] {
            let git_dir = rumpelpod::gateway::resolve_git_dir(&checkout.path().join(path)).unwrap();
            assert_eq!(
                get_pod_ref_commit(&git_dir, "refs/rumpelpod/test@test"),
                Some(head.clone())
            );
            assert_eq!(
                get_pod_ref_commit(&git_dir, "refs/rumpelpod/test"),
                Some(head.clone())
            );
            let root_git_dir = rumpelpod::gateway::resolve_git_dir(checkout.path()).unwrap();
            assert_eq!(
                get_pod_ref_commit(&root_git_dir, "refs/rumpelpod/test@test"),
                Some(root_head.clone())
            );
            let pointer = Command::new("git")
                .args(["show", "refs/rumpelpod/test:payload.bin"])
                .current_dir(checkout.path().join(path))
                .success()
                .unwrap();
            let pointer = String::from_utf8(pointer).unwrap();
            let oid = pointer
                .lines()
                .find_map(|line| line.strip_prefix("oid sha256:"))
                .unwrap();
            let object = git_dir
                .join("lfs/objects")
                .join(&oid[..2])
                .join(&oid[2..4])
                .join(oid);
            assert_eq!(fs::read(object).unwrap(), format!("{path}\n").as_bytes());
            for other in paths.into_iter().filter(|other| *other != path) {
                let other_dir =
                    rumpelpod::gateway::resolve_git_dir(&checkout.path().join(other)).unwrap();
                let wrong_object = other_dir
                    .join("lfs/objects")
                    .join(&oid[..2])
                    .join(&oid[2..4])
                    .join(oid);
                assert!(
                    !wrong_object.exists(),
                    "LFS payload for {path} reached {other}"
                );
            }
        }
        let downloaded = pod_command(&b, &b_daemon)
            .args([
                "exec",
                "test",
                "--",
                "sh",
                "-c",
                indoc! {r#"
                set -eu
                cd "$1"
                objects=$(git rev-parse --git-path lfs/objects)
                rm -rf "$objects"
                git lfs fetch host >/dev/null
                git show HEAD:payload.bin | git lfs smudge
            "#},
                "sh",
                path,
            ])
            .success()
            .unwrap();
        assert_eq!(downloaded, format!("{path}\n").as_bytes());
    }
}

#[test]
fn submodule_replacement_rejects_stale_delivery_and_restores_lfs() {
    match executor::executor_mode() {
        executor::ExecutorMode::Docker => {}
        executor::ExecutorMode::Podman
        | executor::ExecutorMode::Ssh
        | executor::ExecutorMode::K8s => {
            executor::skip_test();
            return;
        }
    }
    let (parent, _child, sub_name) = create_test_repo_with_submodule();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&parent, "RUN apk add --no-cache git-lfs", "");
    fs::write(parent.path().join(".rumpelpod.json"), &executor.json).unwrap();
    pod_command(&parent, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            cd child-sub
            git config user.name Test
            git config user.email test@example.com
            git lfs install --local
            git lfs track '*.bin'
            printf 'replacement payload\n' > payload.bin
            git add .gitattributes payload.bin
            git commit --no-verify -m 'Preserve LFS after replacing a submodule'
        "#},
        ])
        .success()
        .unwrap();
    let sub = parent.path().join(&sub_name);
    let old_git = fs::canonicalize(rumpelpod::gateway::resolve_git_dir(&sub).unwrap()).unwrap();
    let head = get_pod_ref_commit(&old_git, "refs/rumpelpod/test").unwrap();
    let pointer = Command::new("git")
        .args(["show", "refs/rumpelpod/test:payload.bin"])
        .current_dir(&sub)
        .success()
        .unwrap();
    let pointer = String::from_utf8(pointer).unwrap();
    let oid = pointer
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .unwrap();
    // Fetched source refs are also old-store acknowledgments. Keeping them in
    // the pod must not excuse an upload to a replacement primary submodule.
    Command::new("git")
        .args(["update-ref", "refs/heads/lfs-source", &head])
        .current_dir(&sub)
        .success()
        .unwrap();
    pod_command(&parent, &daemon)
        .args([
            "exec", "test", "--", "git", "-C", &sub_name, "fetch", "host",
        ])
        .success()
        .unwrap();
    fs::remove_dir_all(&sub).unwrap();
    fs::remove_dir_all(&old_git).unwrap();
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .current_dir(parent.path())
        .success()
        .unwrap();
    let replacement_git = rumpelpod::gateway::resolve_git_dir(&sub).unwrap();
    let stale = pod_command(&parent, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            cd child-sub
            id=$(git config rumpelpod.primary-client)
            git push "rumpelpod-client-$id"
        "#},
        ])
        .output()
        .unwrap();
    assert!(
        !stale.status.success(),
        "stale delivery unexpectedly succeeded"
    );
    assert_eq!(
        get_pod_ref_commit(&replacement_git, "refs/rumpelpod/test"),
        None
    );
    assert_eq!(
        get_pod_ref_commit(&replacement_git, "refs/rumpelpod/test@test"),
        None
    );
    pod_command(&parent, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    assert_eq!(
        get_pod_ref_commit(&replacement_git, "refs/rumpelpod/test"),
        Some(head.clone())
    );
    assert_eq!(
        get_pod_ref_commit(&replacement_git, "refs/rumpelpod/test@test"),
        Some(head)
    );
    let object = replacement_git
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid);
    assert_eq!(fs::read(object).unwrap(), b"replacement payload\n");
}
