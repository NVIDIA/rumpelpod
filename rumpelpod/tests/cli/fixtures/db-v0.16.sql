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
INSERT INTO db_meta VALUES ('schema_version', '83531e13ac28b99284d005317280abaeb828a7b1ec6cde42ee4887883d5f0b64');
