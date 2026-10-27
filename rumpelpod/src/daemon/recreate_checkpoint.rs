// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::{self, File};
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use indoc::{formatdoc, indoc};

use crate::executor::{ExecRequest, Executor};
use crate::pod::PodClient;

pub(super) struct RecreateCheckpoint {
    directory: PathBuf,
    repo: PathBuf,
    pub agents: Vec<&'static str>,
}

async fn run(
    executor: &Executor,
    container: &str,
    workspace: &Path,
    script: &str,
    stdin: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    let output = executor
        .exec_async(
            container,
            ExecRequest {
                cmd: vec![
                    super::RUMPEL_CONTAINER_BIN.into(),
                    "container-exec".into(),
                    "--workdir".into(),
                    workspace.to_string_lossy().into_owned(),
                    "--".into(),
                    "sh".into(),
                    "-c".into(),
                    script.into(),
                ],
                workdir: None,
                env: Vec::new(),
                stdin,
            },
        )
        .await?;
    if output.exit_code != 0 {
        return Err(anyhow::anyhow!(
            "Saving or restoring pod work failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

impl RecreateCheckpoint {
    fn path(repo: &Path, name: &str) -> Result<PathBuf> {
        let database = super::db::db_path()?;
        let identity = crate::pod_metadata::client_identity(repo, false)?;
        Ok(database
            .parent()
            .context("database has no directory")?
            .join("recreate-checkpoints")
            .join(format!("{}-{name}", identity.id)))
    }

    pub fn require_resolved(repo: &Path, name: &str) -> Result<()> {
        let path = Self::path(repo, name)?;
        if path.try_exists()? {
            return Err(anyhow::anyhow!("A recreation recovery checkpoint remains at '{}'. Follow its README before recreating this pod again.", path.display()));
        }
        Ok(())
    }

    pub async fn capture(
        executor: &Executor,
        container: &str,
        token: &str,
        workspace: &Path,
        repo: &Path,
        name: &str,
    ) -> Result<Self> {
        Self::require_resolved(repo, name)?;
        let directory = Self::path(repo, name)?;
        let parent = directory.parent().context("checkpoint has no parent")?;
        fs::create_dir_all(parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        // The bundle owns its objects even if the source uses alternates. A
        // temporary index keeps a failed capture from staging the user's files.
        // The extra commit also saves staged blobs that differ from working files.
        let script = indoc! {r#"
            set -eu
            submodules=$(git submodule foreach --quiet 'printf "%s\n" "$displaypath"')
            if [ -n "$submodules" ]; then
                printf 'Recreation cannot yet preserve initialized submodules: %s\n' "$submodules" >&2
                exit 1
            fi
            modules=$(git rev-parse --path-format=absolute --git-path modules)
            if [ -d "$modules" ]; then
                repositories=$(ls -A "$modules")
                if [ -n "$repositories" ]; then
                    printf '%s\n' 'Recreation cannot yet preserve stored submodule repositories.' >&2
                    exit 1
                fi
            fi
            if git config --get lfs.storage >/dev/null; then
                printf '%s\n' 'Recreation cannot yet preserve a custom LFS storage directory.' >&2
                exit 1
            fi
            snapshot_dir=$(mktemp -d)
            trap 'rm -rf "$snapshot_dir"' EXIT
            git rev-parse HEAD > "$snapshot_dir/HEAD"
            git symbolic-ref -q HEAD > "$snapshot_dir/HEAD.ref" || test "$?" -eq 1
            git for-each-ref --format='%(refname) %(objectname)' > "$snapshot_dir/refs"
            index_tree=$(git write-tree)
            git -c user.name=Rumpelpod -c user.email=checkpoint@localhost -c commit.gpgsign=false commit-tree "$index_tree" -p HEAD -m 'Recreation index checkpoint' > "$snapshot_dir/INDEX.commit"
            git bundle create "$snapshot_dir/repository.bundle" --all HEAD "$(cat "$snapshot_dir/INDEX.commit")"
            index=$(git rev-parse --git-path index)
            if [ -f "$index" ]; then
                cp "$index" "$snapshot_dir/index"
            else
                GIT_INDEX_FILE="$snapshot_dir/index" git read-tree HEAD
            fi
            GIT_INDEX_FILE="$snapshot_dir/index" git -c filter.lfs.process= -c filter.lfs.clean= -c filter.lfs.required=false add -A
            GIT_INDEX_FILE="$snapshot_dir/index" git diff --cached --binary HEAD > "$snapshot_dir/changes.patch"
            common=$(git rev-parse --path-format=absolute --git-common-dir)
            if [ -d "$common/lfs/objects" ]; then
                tar -chf "$snapshot_dir/lfs.tar" -C "$common/lfs" objects
            else
                mkdir "$snapshot_dir/objects"
                tar -cf "$snapshot_dir/lfs.tar" -C "$snapshot_dir" objects
            fi
            git rev-parse HEAD > "$snapshot_dir/HEAD.after"
            git for-each-ref --format='%(refname) %(objectname)' > "$snapshot_dir/refs.after"
            cmp "$snapshot_dir/HEAD" "$snapshot_dir/HEAD.after"
            cmp "$snapshot_dir/refs" "$snapshot_dir/refs.after"
            tar -cf - -C "$snapshot_dir" repository.bundle changes.patch HEAD HEAD.ref INDEX.commit refs lfs.tar
        "#};
        let archive = run(executor, container, workspace, script, None)
            .await
            .context("The pod was not deleted because its recovery copy could not be saved.")?;
        tar::Archive::new(Cursor::new(archive)).unpack(staging.path())?;
        let port = super::read_container_server_port_async(executor, container).await?;
        let proxy = crate::exec_proxy::start_pod_http_proxy_in_container(
            executor.clone(),
            container.into(),
            port,
        )
        .await?;
        let pod = PodClient::new_with_timeout(
            &format!("http://127.0.0.1:{}", proxy.port),
            token,
            Duration::from_secs(30),
        )?;
        let mut agents = Vec::new();
        for &agent in super::AGENT_NAMES {
            if let Some(bytes) = super::snapshot_agent_files(&pod, agent).await? {
                fs::write(staging.path().join(format!("{agent}.tar")), bytes)?;
                agents.push(agent);
            }
        }
        let readme = formatdoc! {"
            Recovery copy for pod {name}

            The old pod may have been removed. Keep this directory until its work
            has been recovered. These files can contain credentials.

            Run the following from this directory to make an independent checkout:

                GIT_LFS_SKIP_SMUDGE=1 git clone repository.bundle recovered
                cd recovered
                git bundle unbundle ../repository.bundle
                GIT_LFS_SKIP_SMUDGE=1 git switch --detach $(cat ../HEAD)
                mkdir -p .git/lfs
                tar -xf ../lfs.tar -C .git/lfs
                git lfs checkout
                git apply --binary ../changes.patch
                git read-tree $(cat ../INDEX.commit)^{{tree}}

            HEAD.ref records the original active branch. refs records all saved
            ref names and object IDs, including tags and stashes. INDEX.commit
            preserves staged content independently of the working files. The bundle
            contains their objects. Restore additional refs with git update-ref.
            Extract each agent's .tar archive under the intended user's home
            directory to recover that agent's saved files.

            After verifying the recovered files and commits, move this entire
            directory elsewhere to allow another recreation. Keep that copy
            until recovery is complete.
        "};
        fs::write(staging.path().join("README"), readme)?;
        for entry in fs::read_dir(staging.path())? {
            let entry = entry?;
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o600))?;
            File::open(entry.path())?.sync_all()?;
        }
        File::open(staging.path())?.sync_all()?;
        fs::rename(staging.path(), &directory)?;
        File::open(parent)?.sync_all()?;
        Ok(Self {
            directory,
            repo: repo.to_path_buf(),
            agents,
        })
    }

    pub fn failure(&self, error: anyhow::Error) -> anyhow::Error {
        error.context(format!(
            "The recovery checkpoint is at '{}'. Follow its README before another recreation.",
            self.directory.display()
        ))
    }

    pub fn finish(self) -> Result<()> {
        fs::remove_dir_all(&self.directory).with_context(|| {
            format!(
                "The pod was restored, but its recovery checkpoint could not be removed at '{}'.",
                self.directory.display()
            )
        })
    }

    pub async fn restore(
        &self,
        pod: &PodClient,
        executor: &Executor,
        container: &str,
        workspace: &Path,
    ) -> Result<Vec<&'static str>> {
        let mut archive = tar::Builder::new(Vec::new());
        for name in [
            "repository.bundle",
            "HEAD",
            "HEAD.ref",
            "INDEX.commit",
            "refs",
            "lfs.tar",
        ] {
            archive.append_path_with_name(self.directory.join(name), name)?;
        }
        let bytes = archive.into_inner()?;
        let script = indoc! {r#"
            set -eu
            restore_dir=$(mktemp -d)
            trap 'rm -rf "$restore_dir"' EXIT
            tar -xf - -C "$restore_dir"
            export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null
            git bundle unbundle "$restore_dir/repository.bundle"
            common=$(git rev-parse --path-format=absolute --git-common-dir)
            mkdir -p "$common/lfs"
            tar -xf "$restore_dir/lfs.tar" -C "$common/lfs"
            git for-each-ref --format='%(refname)' > "$restore_dir/current-refs"
            while IFS= read -r ref; do
                case "$ref" in
                    refs/remotes/host/*|refs/remotes/rumpelpod/*|refs/remotes/rumpelpod-client-*/*|refs/remotes/source-pod/*|refs/rumpelpod-delivery/*) ;;
                    *) git update-ref -d "$ref" ;;
                esac
            done < "$restore_dir/current-refs"
            while read -r ref oid; do
                case "$ref" in
                    refs/remotes/host/*|refs/remotes/rumpelpod/*|refs/remotes/rumpelpod-client-*/*|refs/remotes/source-pod/*|refs/rumpelpod-delivery/*) ;;
                    *) git update-ref "$ref" "$oid" ;;
                esac
            done < "$restore_dir/refs"
            head=$(cat "$restore_dir/HEAD")
            branch=$(cat "$restore_dir/HEAD.ref")
            if [ -n "$branch" ]; then
                git symbolic-ref HEAD "$branch"
            else
                git update-ref --no-deref HEAD "$head"
            fi
            git reset --hard "$head"
        "#};
        run(executor, container, workspace, script, Some(bytes)).await?;
        let patch = fs::read(self.directory.join("changes.patch"))?;
        if !patch.is_empty() {
            pod.git_patch_apply_async(&patch).await?;
        }
        run(
            executor,
            container,
            workspace,
            indoc! {r#"
            set -eu
            IFS= read -r index_commit
            git read-tree "$index_commit^{tree}"
        "#},
            Some(fs::read(self.directory.join("INDEX.commit"))?),
        )
        .await?;
        for &agent in &self.agents {
            pod.put_agent_files_async(
                agent,
                File::open(self.directory.join(format!("{agent}.tar")))?,
                None,
            )
            .await?;
        }
        let capabilities = crate::pod_metadata::ClientCapabilities::capture(&self.repo)?;
        pod.git_push_async(&capabilities).await?;
        Ok(self.agents.clone())
    }
}
