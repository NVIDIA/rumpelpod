// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::common::{pod_command, TestDaemon, TestHome, TestRepo};
use indoc::indoc;
use rumpelpod::config::{ContainerEngine, Host};
use rumpelpod::daemon::db;
use rumpelpod::CommandExt;
use rusqlite::{types::Value, Connection};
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

#[test]
fn database_016_upgrade_preserves_rows_and_rolls_back_failures() {
    for fail in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db.sqlite");
        let original = Connection::open(&path).unwrap();
        original
            .execute_batch(include_str!("fixtures/db-v0.16.sql"))
            .unwrap();
        original
            .execute_batch(indoc! {"
            INSERT INTO pods (id, repo_path, name, host, status, on_create_ran,
                post_create_ran, claude_config_copied, agent_processing, token,
                image, devcontainer_json, agent_service, compose_config, local_env,
                created_at, updated_at)
            VALUES (42, '/missing/checkout', 'work', '{\"Localhost\":{\"engine\":\"docker\"}}',
                'deleting', 1, 1, 1, 1, 'original-secret', 'old-image', '{}',
                'agent', '{\"services\":{}}', '[\"KEY=value\"]',
                '2026-01-01T00:00:00Z', '2026-02-01T00:00:00Z');
            INSERT INTO forwarded_ports VALUES (9, 42, 'agent', 8080, 12345, 'web');
        "})
            .unwrap();
        let before: Vec<Value> = original
            .query_row("SELECT * FROM pods", [], |row| {
                (0..17).map(|i| row.get(i)).collect()
            })
            .unwrap();
        if fail {
            original.execute_batch("CREATE TRIGGER reject_upgrade BEFORE UPDATE ON db_meta BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
        }
        drop(original);
        let result = db::open_db(&path);
        if fail {
            assert!(format!("{:#}", result.unwrap_err()).contains("injected failure"));
            let original = Connection::open(&path).unwrap();
            let hash: String = original
                .query_row("SELECT value FROM db_meta", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                hash,
                "83531e13ac28b99284d005317280abaeb828a7b1ec6cde42ee4887883d5f0b64"
            );
            let columns: i64 = original
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('pods')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(columns, 17);
            original
                .execute_batch("DROP TRIGGER reject_upgrade")
                .unwrap();
        } else {
            drop(result.unwrap());
        }
        for _ in 0..2 {
            let migrated = db::open_db(&path).unwrap();
            let after: Vec<Value> = migrated
                .query_row("SELECT * FROM pods", [], |row| {
                    (0..17).map(|i| row.get(i)).collect()
                })
                .unwrap();
            assert_eq!(before, after);
            let record = db::get_pod_by_id_internal(&migrated, 42.into())
                .unwrap()
                .unwrap();
            assert_eq!(record.protocol, db::PodProtocol::Legacy);
            assert_eq!(record.status, db::PodStatus::Deleting);
            assert_eq!(record.token, "original-secret");
            assert!(record.container_id.is_empty());
            let ports = db::list_forwarded_ports(&migrated, record.id).unwrap();
            assert_eq!(ports.len(), 1);
            assert_eq!(ports[0].local_port, 12345);
            assert_eq!(ports[0].service, "agent");
        }
    }
}

#[test]
fn database_preview_upgrade_keeps_current_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("db.sqlite");
    let repo = TestRepo::new();
    let connection = db::open_db(&path).unwrap();
    let id = db::create_pod(
        &connection,
        repo.path(),
        "preview",
        &Host::Localhost {
            engine: ContainerEngine::Docker,
        },
        "secret",
        "image",
        "{}",
        "[]",
    )
    .unwrap();
    connection.execute_batch("ALTER TABLE pods DROP COLUMN protocol; UPDATE db_meta SET value = '6e54db07a0af00a21a5a33ffb704af6c8cfdcff2480480d7f35111a471cace68' WHERE key = 'schema_version';").unwrap();
    drop(connection);
    let connection = db::open_db(&path).unwrap();
    let pod = db::get_pod_by_id_internal(&connection, id)
        .unwrap()
        .unwrap();
    assert_eq!(pod.protocol, db::PodProtocol::MultiClient);
    assert_eq!(pod.token, "secret");
}
