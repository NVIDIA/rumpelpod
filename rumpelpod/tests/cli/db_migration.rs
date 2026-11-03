// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::common::{pod_command, TestDaemon, TestHome, TestRepo};
use rumpelpod::config::{ContainerEngine, Host};
use rumpelpod::daemon::db;
use rumpelpod::CommandExt;
use rusqlite::Connection;
use std::fs;

#[test]
fn daemon_restore_failure_keeps_recovery_commands_available() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let path = home.path().join("state/rumpelpod/db.sqlite");
    let conn = db::open_db(&path).unwrap();
    let id = db::create_pod(
        &conn,
        repo.path(),
        "broken-config",
        &Host::Localhost {
            engine: ContainerEngine::Docker,
        },
        "token",
        "image",
        "{}",
        "[]",
    )
    .unwrap();
    db::update_pod_status(&conn, id, db::PodStatus::Ready).unwrap();
    db::record_agent_activity(&conn, repo.path(), "broken-config", "token", true).unwrap();
    drop(conn);
    fs::write(repo.path().join(".rumpelpod.json"), "{ invalid").unwrap();

    let daemon = TestDaemon::start(&home);
    pod_command(&repo, &daemon)
        .args(["delete", "--forget", "broken-config"])
        .success()
        .expect("a broken processing pod must not prevent recovery commands");
    let conn = db::open_db(&path).unwrap();
    assert!(db::get_pod(&conn, repo.path(), "broken-config")
        .unwrap()
        .is_none());
}

#[test]
fn database_version_errors_preserve_existing_data() {
    for fault in ["unknown-version", "missing-version", "missing-table"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db.sqlite");
        let connection = db::open_db(&path).unwrap();
        connection.execute_batch("CREATE TABLE preserved (value TEXT NOT NULL); INSERT INTO preserved VALUES ('pod state');").unwrap();
        match fault {
            "unknown-version" => connection
                .execute(
                    "UPDATE db_meta SET value = 'unknown' WHERE key = 'schema_version'",
                    [],
                )
                .unwrap(),
            "missing-version" => connection
                .execute("DELETE FROM db_meta WHERE key = 'schema_version'", [])
                .unwrap(),
            "missing-table" => connection.execute("DROP TABLE db_meta", []).unwrap(),
            _ => unreachable!(),
        };
        drop(connection);
        let error = db::open_db(&path).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("was not changed"), "{message}");
        assert!(!message.contains("rm "), "{message}");
        let connection = Connection::open(&path).unwrap();
        let value: String = connection
            .query_row("SELECT value FROM preserved", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "pod state");
    }
}

#[test]
fn database_initialization_recovers_only_empty_files() {
    let directory = tempfile::tempdir().unwrap();
    let empty = directory.path().join("empty.sqlite");
    fs::write(&empty, []).unwrap();
    let connection = db::open_db(&empty).unwrap();
    let count: i64 = connection
        .query_row("SELECT count(*) FROM pods", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    let invalid = directory.path().join("invalid.sqlite");
    let content = b"An existing file must not be replaced just because it is not SQLite.";
    fs::write(&invalid, content).unwrap();
    assert!(db::open_db(&invalid).is_err());
    assert_eq!(fs::read(invalid).unwrap(), content);
}
