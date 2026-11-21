CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- One row per Plaid Item (one bank login).
CREATE TABLE items (
    item_id          TEXT PRIMARY KEY,
    institution_id   TEXT,
    institution_name TEXT NOT NULL,
    cursor           TEXT,
    last_sync        TEXT,
    status           TEXT NOT NULL DEFAULT 'ok',  -- ok | relink | error
    error            TEXT
);

CREATE TABLE accounts (
    id              TEXT PRIMARY KEY,
    item_id         TEXT REFERENCES items(item_id),  -- NULL for manual/imported accounts
    institution     TEXT NOT NULL,
    name            TEXT NOT NULL,
    mask            TEXT,
    type            TEXT NOT NULL,
    subtype         TEXT,
    balance_cents   INTEGER NOT NULL DEFAULT 0,      -- liabilities stored negative
    available_cents INTEGER,
    currency        TEXT NOT NULL DEFAULT 'USD',
    hidden          INTEGER NOT NULL DEFAULT 0,
    updated_at      TEXT
);

CREATE TABLE balance_history (
    account_id    TEXT NOT NULL,
    date          TEXT NOT NULL,
    balance_cents INTEGER NOT NULL,
    PRIMARY KEY (account_id, date)
);

CREATE TABLE categories (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL  -- expense | income | transfer
);

CREATE TABLE transactions (
    id              TEXT PRIMARY KEY,
    account_id      TEXT NOT NULL,
    date            TEXT NOT NULL,
    name            TEXT NOT NULL,
    merchant_name   TEXT,
    amount_cents    INTEGER NOT NULL,                -- negative = outflow
    pending         INTEGER NOT NULL DEFAULT 0,
    pending_txn_id  TEXT,
    pfc_primary     TEXT,
    pfc_detailed    TEXT,
    category_id     INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    category_source TEXT NOT NULL DEFAULT 'none',    -- user | rule | default | plaid | none
    is_transfer     INTEGER NOT NULL DEFAULT 0,
    notes           TEXT,
    source          TEXT NOT NULL                    -- plaid | ofx | csv | demo
);
CREATE INDEX transactions_date ON transactions(date);
CREATE INDEX transactions_account_date ON transactions(account_id, date);

CREATE TABLE rules (
    id          INTEGER PRIMARY KEY,
    field       TEXT NOT NULL DEFAULT 'any',         -- any | merchant | name
    match_type  TEXT NOT NULL DEFAULT 'contains',    -- contains | exact | regex
    pattern     TEXT NOT NULL,
    account_id  TEXT,
    min_cents   INTEGER,
    max_cents   INTEGER,
    category_id INTEGER NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    priority    INTEGER NOT NULL DEFAULT 0
);
