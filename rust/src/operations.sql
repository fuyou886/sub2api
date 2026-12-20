CREATE TABLE IF NOT EXISTS payment_orders (
    id TEXT PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users(id),
    idem TEXT NOT NULL,
    live BIGINT NOT NULL CHECK(live IN (0,1)),
    cents BIGINT NOT NULL CHECK(cents BETWEEN 50 AND 99999999),
    created BIGINT NOT NULL,
    updated BIGINT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('creating','pending','paid','canceled')),
    intent TEXT UNIQUE,
    UNIQUE(user_id,idem)
);
CREATE INDEX IF NOT EXISTS orders_owner ON payment_orders(user_id,created);
CREATE INDEX IF NOT EXISTS orders_created ON payment_orders(created);
CREATE TABLE IF NOT EXISTS payment_credits (
    order_id TEXT PRIMARY KEY REFERENCES payment_orders(id),
    intent TEXT NOT NULL UNIQUE,
    user_id BIGINT NOT NULL REFERENCES users(id),
    cents BIGINT NOT NULL,
    created BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_events (
    id TEXT PRIMARY KEY,
    actor BIGINT NOT NULL,
    subject BIGINT NOT NULL REFERENCES users(id),
    action TEXT NOT NULL,
    details TEXT NOT NULL,
    created BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS audit_time ON audit_events(created,id);
CREATE INDEX IF NOT EXISTS audit_subject ON audit_events(subject,created);
CREATE TABLE IF NOT EXISTS payment_mode (
    singleton BIGINT PRIMARY KEY CHECK(singleton=1),
    live BIGINT NOT NULL CHECK(live IN (0,1))
);
CREATE TABLE IF NOT EXISTS submitted_forms (
    nonce TEXT PRIMARY KEY,
    expires BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS form_expiry ON submitted_forms(expires);
