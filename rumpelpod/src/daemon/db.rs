// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! SQLite database for persisting pod metadata.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use indoc::indoc;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::config::Host;

/// Strongly-typed wrapper for pod database IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PodId(i64);

impl From<i64> for PodId {
    fn from(id: i64) -> Self {
        PodId(id)
    }
}

impl From<PodId> for i64 {
    fn from(id: PodId) -> Self {
        id.0
    }
}

/// Status of a pod in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodStatus {
    /// Pod is being initialized (container creation, git setup, etc.)
    Initializing,
    /// Pod is fully initialized and ready
    Ready,
    /// Pod initialization failed
    Error,
    /// Pod container is being stopped in the background
    Stopping,
    /// Pod container is being deleted in the background
    Deleting,
    /// Background deletion failed after all retries
    DeleteFailed,
}

impl PodStatus {
    fn as_str(&self) -> &'static str {
        match self {
            PodStatus::Initializing => "initializing",
            PodStatus::Ready => "ready",
            PodStatus::Error => "error",
            PodStatus::Stopping => "stopping",
            PodStatus::Deleting => "deleting",
            PodStatus::DeleteFailed => "delete_failed",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "initializing" => Some(PodStatus::Initializing),
            "ready" => Some(PodStatus::Ready),
            "error" => Some(PodStatus::Error),
            "stopping" => Some(PodStatus::Stopping),
            "deleting" => Some(PodStatus::Deleting),
            "delete_failed" => Some(PodStatus::DeleteFailed),
            _ => None,
        }
    }
}

/// The container runtime and persistent state contract used when this pod was
/// created. Reconnecting must not silently replace the code inside a pod.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodProtocol {
    Legacy,
    MultiClient,
}

impl PodProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::MultiClient => "multi-client",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "legacy" => Some(Self::Legacy),
            "multi-client" => Some(Self::MultiClient),
            _ => None,
        }
    }
}

/// Information about a pod from the database.
#[derive(Debug, Clone)]
pub struct PodRecord {
    pub id: PodId,
    pub protocol: PodProtocol,
    pub checkout_id: String,
    pub store_id: String,
    pub retired: bool,
    pub repo_path: String,
    pub name: String,
    /// The host where the pod runs: "localhost" or "ssh://user@host".
    pub host: String,
    pub status: PodStatus,
    pub token: String,
    pub git_token: String,
    pub container_id: String,
    pub manifest: String,
    pub repo_name: String,
    /// Final image tag passed to create_container. Stored so a fork can
    /// reuse the exact same image without re-resolving devcontainer.json
    /// (which may have changed on the host since pod creation).
    pub image: String,
    /// Legacy pods store raw creation configuration. Multi-client pods store
    /// resolved runtime settings. The protocol determines how to interpret it.
    pub devcontainer_json: String,
    /// Empty for single-container pods; otherwise the Compose agent service.
    pub agent_service: String,
    /// Empty for single-container pods; otherwise rendered Compose JSON.
    pub compose_config: String,
    /// JSON array of "KEY=VALUE" strings -- the --local-env arguments
    /// the pod was created with.
    pub local_env: String,
    pub agent_processing: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Get the database path.
/// Uses $XDG_STATE_HOME/rumpelpod/db.sqlite
pub fn db_path() -> Result<PathBuf> {
    let state_base = std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .expect("could not determine home directory")
                .join(".local/state")
        });

    Ok(state_base.join("rumpelpod").join("db.sqlite"))
}

const SCHEMA_SQL: &str = indoc! {"
    CREATE TABLE pods (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo_path TEXT NOT NULL,
        name TEXT NOT NULL,
        host TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'initializing',
        on_create_ran INTEGER NOT NULL DEFAULT 0,
        post_create_ran INTEGER NOT NULL DEFAULT 0,
        claude_config_copied INTEGER NOT NULL DEFAULT 0,
        agent_processing INTEGER NOT NULL DEFAULT 0,
        token TEXT NOT NULL,
        git_token TEXT NOT NULL DEFAULT '',
        delivery_token TEXT NOT NULL DEFAULT '',
        container_id TEXT NOT NULL DEFAULT '',
        manifest TEXT NOT NULL DEFAULT '',
        repo_name TEXT NOT NULL DEFAULT '',
        protocol TEXT NOT NULL DEFAULT 'multi-client',
        checkout_id TEXT NOT NULL DEFAULT '',
        store_id TEXT NOT NULL DEFAULT '',
        retired INTEGER NOT NULL DEFAULT 0,
        image TEXT NOT NULL,
        devcontainer_json TEXT NOT NULL,
        agent_service TEXT NOT NULL,
        compose_config TEXT NOT NULL,
        local_env TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE(repo_path, name)
    );

    CREATE INDEX idx_pods_lookup
        ON pods(repo_path, name);

    CREATE UNIQUE INDEX idx_pods_checkout ON pods(checkout_id, name) WHERE checkout_id != '';
    CREATE UNIQUE INDEX idx_pods_git_token ON pods(git_token) WHERE git_token != '';
    CREATE UNIQUE INDEX idx_pods_delivery_token ON pods(delivery_token) WHERE delivery_token != '';

    CREATE TABLE forwarded_ports (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        pod_id INTEGER NOT NULL REFERENCES pods(id) ON DELETE CASCADE,
        service TEXT NOT NULL,
        container_port INTEGER NOT NULL,
        local_port INTEGER NOT NULL,
        label TEXT NOT NULL DEFAULT ''
    );

    CREATE INDEX idx_forwarded_ports_pod
        ON forwarded_ports(pod_id);

    CREATE UNIQUE INDEX idx_forwarded_ports_local
        ON forwarded_ports(local_port);

    CREATE TABLE db_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    CREATE TABLE retired_pod_bindings AS SELECT *, '' AS archived_at FROM pods WHERE 0;
    CREATE TABLE retired_forwarded_ports AS SELECT *, '' AS archived_at FROM forwarded_ports WHERE 0;

"};

const PRE_COMPOSE_SCHEMA_HASH: &str =
    "ec97b2b08dddd29a2db5e026fb8bdaf2f2458743a797d713dcf72ad98b40d80e";

const PRE_ACTIVITY_SCHEMA_HASH: &str =
    "6a7f9bd88d8806b6478f319de1854599504a3df0b02349ed5d10faab621ac337";

// host/main immediately before repository-scoped pod identities.
const LEGACY_SCHEMA_HASH: &str = "83531e13ac28b99284d005317280abaeb828a7b1ec6cde42ee4887883d5f0b64";
const PRE_BINDING_SCHEMA_HASH: &str =
    "00e328d20b1df2ad20a8a68bdcaada14cc00787d7bc6dbf2843a5ba88593b0a0";
const BINDING_MIGRATION_SQL: &str = indoc! {"
    ALTER TABLE pods ADD COLUMN checkout_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN store_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;
"};
const BINDING_INDEX_SQL: &str = indoc! {"
    CREATE UNIQUE INDEX idx_pods_checkout ON pods(checkout_id, name) WHERE checkout_id != '';
    CREATE UNIQUE INDEX idx_pods_git_token ON pods(git_token) WHERE git_token != '';
    CREATE UNIQUE INDEX idx_pods_delivery_token ON pods(delivery_token) WHERE delivery_token != '';
    CREATE TABLE retired_pod_bindings AS SELECT *, '' AS archived_at FROM pods WHERE 0;
    CREATE TABLE retired_forwarded_ports AS SELECT *, '' AS archived_at FROM forwarded_ports WHERE 0;

"};

const PRE_PROTOCOL_SCHEMA_HASH: &str =
    "79b8889a1998d9e9834794ecf628c2c846d89d472f235d09be8f3b44fd01455a";

const LEGACY_MIGRATION_SQL: &str = indoc! {"
    ALTER TABLE pods ADD COLUMN git_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN delivery_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN container_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN manifest TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN repo_name TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN protocol TEXT NOT NULL DEFAULT 'legacy';
    ALTER TABLE pods ADD COLUMN checkout_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN store_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;
"};

const PRE_PROTOCOL_MIGRATION_SQL: &str = indoc! {"
    ALTER TABLE pods ADD COLUMN protocol TEXT NOT NULL DEFAULT 'multi-client';
    ALTER TABLE pods ADD COLUMN checkout_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN store_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;
"};

const PRE_ACTIVITY_MIGRATION_SQL: &str = indoc! {"
    ALTER TABLE pods
        ADD COLUMN agent_processing INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE pods ADD COLUMN git_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN delivery_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN container_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN manifest TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN repo_name TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN protocol TEXT NOT NULL DEFAULT 'legacy';
    ALTER TABLE pods ADD COLUMN checkout_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN store_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;
"};

const PRE_COMPOSE_MIGRATION_SQL: &str = indoc! {"
    ALTER TABLE pods
        ADD COLUMN agent_service TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods
        ADD COLUMN compose_config TEXT NOT NULL DEFAULT '';
    ALTER TABLE forwarded_ports
        ADD COLUMN service TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods
        ADD COLUMN agent_processing INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE pods ADD COLUMN git_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN delivery_token TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN container_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN manifest TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN repo_name TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN protocol TEXT NOT NULL DEFAULT 'legacy';
    ALTER TABLE pods ADD COLUMN checkout_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN store_id TEXT NOT NULL DEFAULT '';
    ALTER TABLE pods ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;
"};

fn get_schema_hash() -> String {
    let mut hasher = Sha256::new();
    hasher.update(SCHEMA_SQL);
    hex::encode(hasher.finalize())
}

/// Open a database connection, creating the database and tables if needed.
pub fn open_db(path: &Path) -> Result<Connection> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            let parent = parent.display();
            format!("failed to create directory {parent}")
        })?;
    }

    if !path.exists() {
        return create_and_init_db(path);
    }

    let mut conn = Connection::open(path).with_context(|| {
        let path = path.display();
        format!("failed to open database at {path}")
    })?;

    // Enable foreign key enforcement
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .context("failed to enable foreign keys")?;

    // Check version
    let current_hash = get_schema_hash();
    let stored_hash: Result<String, _> = conn.query_row(
        "SELECT value FROM db_meta WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    );

    match stored_hash {
        Ok(hash) => {
            if hash != current_hash {
                if hash == PRE_BINDING_SCHEMA_HASH {
                    migrate_schema(&mut conn, BINDING_MIGRATION_SQL, &current_hash)?;
                    return Ok(conn);
                }
                if hash == LEGACY_SCHEMA_HASH {
                    migrate_schema(&mut conn, LEGACY_MIGRATION_SQL, &current_hash)?;
                    return Ok(conn);
                }
                if hash == PRE_PROTOCOL_SCHEMA_HASH {
                    migrate_schema(&mut conn, PRE_PROTOCOL_MIGRATION_SQL, &current_hash)?;
                    return Ok(conn);
                }
                if hash == PRE_COMPOSE_SCHEMA_HASH {
                    migrate_schema(&mut conn, PRE_COMPOSE_MIGRATION_SQL, &current_hash)?;
                    return Ok(conn);
                }
                if hash == PRE_ACTIVITY_SCHEMA_HASH {
                    migrate_schema(&mut conn, PRE_ACTIVITY_MIGRATION_SQL, &current_hash)?;
                    return Ok(conn);
                }
                let path = path.display();
                return Err(anyhow::anyhow!(
                    "database schema mismatch at {path}\nexpected hash: {current_hash}\nfound hash: {hash}\nThe database was not changed. Keep it so existing pods can be migrated."
                ));
            }
        }
        Err(error) => {
            let tables: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |row| row.get(0),
                )
                .context("checking database initialization without changing existing data")?;
            if tables == 0 {
                // A crash can leave the file before the schema transaction commits.
                // Only a database with no tables is safe to initialize as new.
                drop(conn);
                return create_and_init_db(path);
            }
            let path = path.display();
            return Err(error).with_context(|| {
                format!("Cannot read database version at {path}. The database was not changed.")
            });
        }
    }

    Ok(conn)
}

fn migrate_schema(conn: &mut Connection, migration_sql: &str, current_hash: &str) -> Result<()> {
    let tx = conn.transaction().context("starting database migration")?;
    tx.execute_batch(migration_sql)
        .context("adding database columns")?;
    tx.execute_batch(BINDING_INDEX_SQL)
        .context("enforcing unique checkout bindings")?;
    let updated = tx
        .execute(
            "UPDATE db_meta SET value = ? WHERE key = 'schema_version'",
            [current_hash],
        )
        .context("recording migrated database schema")?;
    if updated != 1 {
        return Err(anyhow::anyhow!(
            "Database migration updated {updated} schema version rows. Expected one."
        ));
    }
    tx.commit().context("committing database migration")?;
    Ok(())
}

fn create_and_init_db(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path).with_context(|| {
        let path = path.display();
        format!("failed to open new database at {path}")
    })?;

    // Enable foreign key enforcement
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .context("failed to enable foreign keys")?;

    let tx = conn.transaction()?;

    tx.execute_batch(SCHEMA_SQL)
        .context("failed to initialize database schema")?;

    let hash = get_schema_hash();
    tx.execute(
        "INSERT INTO db_meta (key, value) VALUES ('schema_version', ?)",
        [&hash],
    )
    .context("failed to insert schema version")?;

    tx.commit()?;

    Ok(conn)
}

// --- Pod functions ---

/// Create a new pod record with status "initializing".
///
/// Returns the ID of the new pod.
/// Returns an error if a pod with this repo_path and name already exists.
#[allow(clippy::too_many_arguments)]
pub fn create_pod(
    conn: &Connection,
    repo_path: &Path,
    name: &str,
    host: &Host,
    token: &str,
    image: &str,
    devcontainer_json: &str,
    local_env: &str,
) -> Result<PodId> {
    create_pod_with_compose(
        conn,
        repo_path,
        name,
        host,
        token,
        image,
        devcontainer_json,
        "",
        "",
        local_env,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn create_pod_with_compose(
    conn: &Connection,
    repo_path: &Path,
    name: &str,
    host: &Host,
    token: &str,
    image: &str,
    devcontainer_json: &str,
    agent_service: &str,
    compose_config: &str,
    local_env: &str,
) -> Result<PodId> {
    create_pod_with_compose_protocol(
        conn,
        repo_path,
        name,
        host,
        token,
        image,
        devcontainer_json,
        agent_service,
        compose_config,
        local_env,
        PodProtocol::MultiClient,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn create_pod_with_compose_protocol(
    conn: &Connection,
    repo_path: &Path,
    name: &str,
    host: &Host,
    token: &str,
    image: &str,
    devcontainer_json: &str,
    agent_service: &str,
    compose_config: &str,
    local_env: &str,
    protocol: PodProtocol,
) -> Result<PodId> {
    let now = Utc::now().to_rfc3339();
    let repo_path_str = repo_path.to_string_lossy();
    let host_json = serde_json::to_string(host).context("failed to serialize host")?;

    conn.execute(
        "INSERT INTO pods
            (repo_path, name, host, status, token, image, devcontainer_json,
             agent_service, compose_config, local_env, created_at, updated_at, repo_name, delivery_token, protocol)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            repo_path_str,
            name,
            host_json,
            PodStatus::Initializing.as_str(),
            token,
            image,
            devcontainer_json,
            agent_service,
            compose_config,
            local_env,
            now,
            now,
            match protocol {
                PodProtocol::Legacy => String::new(),
                PodProtocol::MultiClient => crate::pod_metadata::repo_name(repo_path)?,
            },
            match protocol {
                PodProtocol::Legacy => String::new(),
                PodProtocol::MultiClient => crate::pod_metadata::delivery_token(token),
            },
            protocol.as_str(),
        ],
    )
    .context("failed to insert pod")?;

    Ok(PodId(conn.last_insert_rowid()))
}

/// Update the status of a pod.
pub fn update_pod_status(conn: &Connection, id: PodId, status: PodStatus) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE pods SET status = ?, updated_at = ? WHERE id = ?",
        rusqlite::params![status.as_str(), now, i64::from(id)],
    )
    .context("failed to update pod status")?;
    Ok(())
}

fn row_to_pod_record(row: &rusqlite::Row) -> rusqlite::Result<PodRecord> {
    let status_str: String = row.get(4)?;
    let status = PodStatus::from_str(&status_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown pod status '{status_str}'"),
            )
            .into(),
        )
    })?;
    let protocol: String = row.get(18)?;
    let protocol = PodProtocol::from_str(&protocol).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            18,
            rusqlite::types::Type::Text,
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown pod protocol: {protocol}"),
            )
            .into(),
        )
    })?;
    Ok(PodRecord {
        retired: row.get(21)?,
        checkout_id: row.get(19)?,
        store_id: row.get(20)?,
        protocol,
        id: PodId(row.get(0)?),
        repo_path: row.get(1)?,
        name: row.get(2)?,
        host: row.get(3)?,
        status,
        token: row.get(5)?,
        image: row.get(6)?,
        devcontainer_json: row.get(7)?,
        agent_service: row.get(8)?,
        compose_config: row.get(9)?,
        local_env: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        agent_processing: row.get(13)?,
        git_token: row.get(14)?,
        container_id: row.get(15)?,
        manifest: row.get(16)?,
        repo_name: row.get(17)?,
    })
}

/// Get a pod by repo_path and name.
pub fn get_pod(conn: &Connection, repo_path: &Path, name: &str) -> Result<Option<PodRecord>> {
    get_pod_including_retired(conn, repo_path, name)
        .map(|record| record.filter(|record| !record.retired))
}

pub fn get_pod_including_retired(
    conn: &Connection,
    repo_path: &Path,
    name: &str,
) -> Result<Option<PodRecord>> {
    let repo_path_str = repo_path.to_string_lossy();

    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods WHERE repo_path = ? AND name = ?",
        )
        .context("failed to prepare query")?;

    let mut rows = stmt
        .query_map(rusqlite::params![repo_path_str, name], row_to_pod_record)
        .context("failed to query pod")?;

    match rows.next() {
        Some(row) => Ok(Some(row.context("failed to read pod")?)),
        None => Ok(None),
    }
}

/// Get a pod by ID.
pub fn get_pod_by_id_internal(conn: &Connection, id: PodId) -> Result<Option<PodRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods WHERE id = ?",
        )
        .context("failed to prepare query")?;

    let mut rows = stmt
        .query_map(rusqlite::params![i64::from(id)], row_to_pod_record)
        .context("failed to query pod")?;

    match rows.next() {
        Some(row) => Ok(Some(row.context("failed to read pod")?)),
        None => Ok(None),
    }
}

/// Look up a pod by its token.
pub fn get_pod_by_token(conn: &Connection, token: &str) -> Result<Option<PodRecord>> {
    // Empty capability columns mean that a legacy protocol does not use them.
    // They must never make an empty bearer token authenticate a request.
    if token.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods WHERE retired = 0 AND (git_token = ?1 OR delivery_token = ?1 OR (git_token = '' AND token = ?1))",
        )
        .context("failed to prepare query")?;

    let mut rows = stmt
        .query_map(rusqlite::params![token], row_to_pod_record)
        .context("failed to query pod by token")?;

    let record = rows.next().transpose().context("failed to read pod")?;
    if rows.next().is_some() {
        return Err(anyhow::anyhow!("Git credentials match multiple checkout bindings. Run rumpel list --sync from the intended checkout."));
    }
    Ok(record)
}

pub fn record_agent_activity(
    conn: &Connection,
    repo_path: &Path,
    name: &str,
    token: &str,
    processing: bool,
) -> Result<()> {
    // Late observations from a removed or recreated pod must not wake its
    // replacement after the next daemon restart.
    conn.execute(
        "UPDATE pods SET agent_processing = ? WHERE repo_path = ? AND name = ? AND token = ?",
        rusqlite::params![processing, repo_path.to_string_lossy(), name, token],
    )
    .context("persisting last observed agent activity")?;
    Ok(())
}

/// List all pods with the given status, across all repos.
pub fn list_pods_by_status(conn: &Connection, status: PodStatus) -> Result<Vec<PodRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods WHERE retired = 0 AND status = ?
             ORDER BY repo_path ASC, name ASC",
        )
        .context("failed to prepare query")?;

    let rows = stmt
        .query_map(rusqlite::params![status.as_str()], row_to_pod_record)
        .context("failed to query pods by status")?;

    let mut result = Vec::new();
    for row in rows {
        result.push(row.context("failed to read pod row")?);
    }

    Ok(result)
}

/// List all pods for a given repo path.
pub fn list_pods(conn: &Connection, repo_path: &Path) -> Result<Vec<PodRecord>> {
    let repo_path_str = repo_path.to_string_lossy();

    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods WHERE retired = 0 AND repo_path = ?
             ORDER BY name ASC",
        )
        .context("failed to prepare query")?;

    let rows = stmt
        .query_map(rusqlite::params![repo_path_str], row_to_pod_record)
        .context("failed to query pods")?;

    let mut result = Vec::new();
    for row in rows {
        result.push(row.context("failed to read pod row")?);
    }

    Ok(result)
}

/// List all pods across all repos.
pub fn list_all_pods(conn: &Connection) -> Result<Vec<PodRecord>> {
    Ok(list_all_bindings(conn)?
        .into_iter()
        .filter(|record| !record.retired)
        .collect())
}

pub fn list_all_bindings(conn: &Connection) -> Result<Vec<PodRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, repo_path, name, host, status, token, image, devcontainer_json, agent_service, compose_config, local_env, created_at, updated_at, agent_processing, git_token, container_id, manifest, repo_name, protocol, checkout_id, store_id, retired
             FROM pods
             ORDER BY repo_path ASC, name ASC",
        )
        .context("failed to prepare query")?;

    let rows = stmt
        .query_map([], row_to_pod_record)
        .context("failed to query all pods")?;

    let mut result = Vec::new();
    for row in rows {
        result.push(row.context("failed to read pod row")?);
    }

    Ok(result)
}

/// Delete a pod and all rows that reference it.
pub fn delete_pod(conn: &Connection, repo_path: &Path, name: &str) -> Result<bool> {
    let repo_path_str = repo_path.to_string_lossy();
    let count = conn
        .execute(
            "DELETE FROM pods WHERE repo_path = ? AND name = ?",
            rusqlite::params![repo_path_str, name],
        )
        .context("failed to delete pod")?;
    Ok(count > 0)
}

/// Check whether Claude Code config files have been copied into this pod.
pub fn has_claude_config_copied(conn: &Connection, id: PodId) -> Result<bool> {
    let copied: bool = conn
        .query_row(
            "SELECT claude_config_copied FROM pods WHERE id = ?",
            rusqlite::params![i64::from(id)],
            |row| row.get(0),
        )
        .context("failed to query claude_config_copied")?;
    Ok(copied)
}

/// Mark Claude Code config files as having been copied into this pod.
pub fn mark_claude_config_copied(conn: &Connection, id: PodId) -> Result<()> {
    conn.execute(
        "UPDATE pods SET claude_config_copied = 1 WHERE id = ?",
        rusqlite::params![i64::from(id)],
    )
    .context("failed to mark claude_config_copied")?;
    Ok(())
}

pub struct ForwardedPort {
    pub service: String,
    pub container_port: u16,
    pub local_port: u16,
    pub label: String,
}

pub fn insert_forwarded_port(
    conn: &Connection,
    pod_id: PodId,
    service: &str,
    container_port: u16,
    local_port: u16,
    label: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO forwarded_ports (pod_id, service, container_port, local_port, label)
         VALUES (?, ?, ?, ?, ?)",
        rusqlite::params![pod_id.0, service, container_port, local_port, label],
    )
    .context("inserting forwarded port")?;
    Ok(())
}

pub fn list_forwarded_ports(conn: &Connection, pod_id: PodId) -> Result<Vec<ForwardedPort>> {
    let mut stmt = conn
        .prepare(
            "SELECT service, container_port, local_port, label
             FROM forwarded_ports WHERE pod_id = ?
             ORDER BY service, container_port",
        )
        .context("preparing forwarded ports query")?;

    let ports = stmt
        .query_map(rusqlite::params![pod_id.0], |row| {
            Ok(ForwardedPort {
                service: row.get(0)?,
                container_port: row.get(1)?,
                local_port: row.get(2)?,
                label: row.get(3)?,
            })
        })
        .context("querying forwarded ports")?
        .collect::<Result<Vec<_>, _>>()
        .context("reading forwarded port rows")?;

    Ok(ports)
}

pub fn get_all_allocated_local_ports(conn: &Connection) -> Result<Vec<u16>> {
    let mut stmt = conn
        .prepare("SELECT local_port FROM forwarded_ports")
        .context("preparing allocated ports query")?;

    let ports = stmt
        .query_map([], |row| row.get(0))
        .context("querying allocated ports")?
        .collect::<Result<Vec<_>, _>>()
        .context("reading allocated port rows")?;

    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_db() -> (TempDir, Connection) {
        let temp_dir = TempDir::with_prefix("rumpelpod-db-test-").unwrap();
        let db_path = temp_dir.path().join("test.db");
        let conn = open_db(&db_path).unwrap();
        (temp_dir, conn)
    }

    fn localhost() -> Host {
        Host::Localhost {
            engine: crate::config::ContainerEngine::Docker,
        }
    }

    // --- Pod tests ---

    #[test]
    fn test_create_and_get_pod() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        let id = create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();
        assert!(i64::from(id) > 0);

        let pod = get_pod(&conn, &repo_path, "dev").unwrap().unwrap();
        assert_eq!(pod.id, id);
        assert_eq!(pod.name, "dev");
        assert_eq!(pod.host, serde_json::to_string(&localhost()).unwrap());
        assert_eq!(pod.status, PodStatus::Initializing);
    }

    #[test]
    fn agent_activity_survives_restart_and_rejects_stale_tokens() {
        let (directory, conn) = test_db();
        let repo = Path::new("/repo");
        create_pod(
            &conn,
            repo,
            "active",
            &localhost(),
            "token",
            "image",
            "{}",
            "[]",
        )
        .unwrap();
        record_agent_activity(&conn, repo, "active", "token", true).unwrap();
        drop(conn);
        let conn = open_db(&directory.path().join("test.db")).unwrap();
        assert!(
            get_pod(&conn, repo, "active")
                .unwrap()
                .unwrap()
                .agent_processing
        );
        record_agent_activity(&conn, repo, "active", "old-token", false).unwrap();
        assert!(
            get_pod(&conn, repo, "active")
                .unwrap()
                .unwrap()
                .agent_processing
        );
        record_agent_activity(&conn, repo, "active", "token", false).unwrap();
        assert!(
            !get_pod(&conn, repo, "active")
                .unwrap()
                .unwrap()
                .agent_processing
        );
    }

    #[test]
    fn test_create_pod_with_host() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        let ssh_host = Host::Ssh {
            ssh_destination: "user@host".to_string(),
            engine: crate::config::ContainerEngine::Docker,
        };
        let id = create_pod(
            &conn,
            &repo_path,
            "remote",
            &ssh_host,
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let pod = get_pod(&conn, &repo_path, "remote").unwrap().unwrap();
        assert_eq!(pod.id, id);
        assert_eq!(pod.host, serde_json::to_string(&ssh_host).unwrap());
    }

    #[test]
    fn test_create_pod_duplicate_fails() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let result = create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_update_pod_status() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        let id = create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let pod = get_pod(&conn, &repo_path, "dev").unwrap().unwrap();
        assert_eq!(pod.status, PodStatus::Initializing);

        update_pod_status(&conn, id, PodStatus::Ready).unwrap();
        let pod = get_pod(&conn, &repo_path, "dev").unwrap().unwrap();
        assert_eq!(pod.status, PodStatus::Ready);

        update_pod_status(&conn, id, PodStatus::Error).unwrap();
        let pod = get_pod(&conn, &repo_path, "dev").unwrap().unwrap();
        assert_eq!(pod.status, PodStatus::Error);
    }

    #[test]
    fn test_list_pods() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        let ssh_host = Host::Ssh {
            ssh_destination: "remote".to_string(),
            engine: crate::config::ContainerEngine::Docker,
        };
        create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();
        create_pod(
            &conn,
            &repo_path,
            "test",
            &ssh_host,
            "second-test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let pods = list_pods(&conn, &repo_path).unwrap();
        assert_eq!(pods.len(), 2);
        assert_eq!(pods[0].name, "dev");
        assert_eq!(pods[1].name, "test");
        assert_eq!(pods[1].host, serde_json::to_string(&ssh_host).unwrap());
    }

    #[test]
    fn test_list_pods_filters_by_repo() {
        let (_temp_dir, conn) = test_db();

        let repo1 = PathBuf::from("/home/user/project1");
        let repo2 = PathBuf::from("/home/user/project2");

        create_pod(
            &conn,
            &repo1,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();
        create_pod(
            &conn,
            &repo2,
            "dev",
            &localhost(),
            "second-test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let repo1_pods = list_pods(&conn, &repo1).unwrap();
        assert_eq!(repo1_pods.len(), 1);
        assert_eq!(repo1_pods[0].repo_path, repo1.to_string_lossy());

        let repo2_pods = list_pods(&conn, &repo2).unwrap();
        assert_eq!(repo2_pods.len(), 1);
        assert_eq!(repo2_pods[0].repo_path, repo2.to_string_lossy());
    }

    #[test]
    fn test_delete_pod() {
        let (_temp_dir, conn) = test_db();

        let repo_path = PathBuf::from("/home/user/project");

        create_pod(
            &conn,
            &repo_path,
            "dev",
            &localhost(),
            "test-token",
            "img:tag",
            "{}",
            "[]",
        )
        .unwrap();

        let deleted = delete_pod(&conn, &repo_path, "dev").unwrap();
        assert!(deleted);

        let pod = get_pod(&conn, &repo_path, "dev").unwrap();
        assert!(pod.is_none());

        let deleted = delete_pod(&conn, &repo_path, "dev").unwrap();
        assert!(!deleted);
    }

    #[test]
    fn test_db_versioning_mismatch() {
        let temp_dir = TempDir::with_prefix("rumpelpod-db-test-mismatch-").unwrap();
        let db_path = temp_dir.path().join("test.db");

        // 1. Create DB with wrong version hash manually
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute(
                "INSERT INTO db_meta (key, value) VALUES ('schema_version', 'wrong_hash')",
                [],
            )
            .unwrap();
        }

        // 2. Open should fail
        let result = open_db(&db_path);
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(err.to_string().contains("database schema mismatch"));
        assert!(err.to_string().contains("was not changed"));
    }
}
