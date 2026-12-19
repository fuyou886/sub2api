PRAGMA journal_mode=WAL;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS users(
 id INTEGER PRIMARY KEY,
 email TEXT NOT NULL UNIQUE COLLATE NOCASE,
 password TEXT,
 active INTEGER NOT NULL DEFAULT 1,
 balance INTEGER NOT NULL DEFAULT 0,
 concurrency INTEGER NOT NULL DEFAULT 4,
 group_id INTEGER
);
INSERT OR IGNORE INTO users(id,email,concurrency) VALUES(1,'admin@localhost',100);
CREATE TABLE IF NOT EXISTS sessions(
 digest BLOB PRIMARY KEY,
 user_id INTEGER NOT NULL REFERENCES users(id),
 expires INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS api_keys(
 id INTEGER PRIMARY KEY,
 user_id INTEGER NOT NULL REFERENCES users(id),
 digest BLOB UNIQUE NOT NULL,
 hint TEXT NOT NULL,
 policy TEXT NOT NULL,
 used INTEGER NOT NULL DEFAULT 0,
 created INTEGER NOT NULL DEFAULT(unixepoch()),
 deleted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS keys_owner ON api_keys(user_id,deleted);
CREATE TABLE IF NOT EXISTS subscriptions(
 user_id INTEGER NOT NULL REFERENCES users(id),
 group_id INTEGER NOT NULL,
 expires INTEGER NOT NULL,
 daily_limit INTEGER NOT NULL,
 PRIMARY KEY(user_id,group_id)
);
CREATE TABLE IF NOT EXISTS requests(
 id INTEGER PRIMARY KEY,
 key_id INTEGER NOT NULL REFERENCES api_keys(id),
 user_id INTEGER NOT NULL REFERENCES users(id),
 group_id INTEGER NOT NULL,
 subscription INTEGER NOT NULL,
 model TEXT NOT NULL,
 account TEXT,
 started INTEGER NOT NULL DEFAULT(unixepoch()),
 duration_ms INTEGER,
 status INTEGER NOT NULL DEFAULT 0,
 input INTEGER NOT NULL DEFAULT 0,
 output INTEGER NOT NULL DEFAULT 0,
 cache_read INTEGER NOT NULL DEFAULT 0,
 cache_write INTEGER NOT NULL DEFAULT 0,
 cost INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS requests_key ON requests(key_id,started);
CREATE INDEX IF NOT EXISTS requests_user ON requests(user_id,started);
CREATE INDEX IF NOT EXISTS pending ON requests(user_id) WHERE status=0;
CREATE INDEX IF NOT EXISTS deferred ON requests(started) WHERE status=102;
CREATE TABLE IF NOT EXISTS tasks(
 key_id INTEGER NOT NULL REFERENCES api_keys(id),
 kind TEXT NOT NULL,
 remote_id TEXT NOT NULL,
 request_id INTEGER NOT NULL UNIQUE REFERENCES requests(id),
 price TEXT NOT NULL,
 seconds INTEGER NOT NULL,
 multiplier REAL NOT NULL,
 account TEXT NOT NULL,
 model TEXT NOT NULL,
 created INTEGER NOT NULL DEFAULT(unixepoch()),
 PRIMARY KEY(key_id,kind,remote_id)
);
CREATE TABLE IF NOT EXISTS redeem_codes(
 digest BLOB PRIMARY KEY,
 amount INTEGER NOT NULL,
 redeemed_by INTEGER REFERENCES users(id),
 redeemed_at INTEGER
);
PRAGMA user_version=1;
