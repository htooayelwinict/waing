CREATE TABLE settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    revision INTEGER NOT NULL CHECK(revision >= 0),
    roster_id TEXT NOT NULL CHECK(length(roster_id) = 32)
);
INSERT INTO settings VALUES (1, 1, 0, lower(hex(randomblob(16))));
CREATE TABLE bots (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    home_identity TEXT,
    paused INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL,
    active_work INTEGER NOT NULL DEFAULT 0 CHECK(active_work >= 0)
);
CREATE TABLE operations (
    operation_id TEXT PRIMARY KEY NOT NULL,
    digest TEXT NOT NULL,
    revision INTEGER NOT NULL UNIQUE,
    result TEXT NOT NULL,
    history TEXT NOT NULL CHECK(length(history) = 64)
);
CREATE TABLE home_changes (
    id TEXT PRIMARY KEY NOT NULL,
    operation_id TEXT UNIQUE,
    home_identity TEXT,
    parent_inode TEXT,
    emptied INTEGER NOT NULL DEFAULT 0 CHECK(emptied IN (0,1)),
    change TEXT NOT NULL CHECK(change IN ('create','update','delete'))
);
PRAGMA user_version = 1;
