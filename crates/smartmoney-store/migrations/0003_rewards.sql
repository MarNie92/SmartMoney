-- Paper test "rewards20": simulated market making for liquidity rewards.
CREATE TABLE mm_markets (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    condition_id    TEXT NOT NULL UNIQUE,       -- a market is entered once
    event_slug      TEXT,
    question        TEXT,
    token_id        TEXT NOT NULL,              -- outcome 0, the quoted side
    end_date        INTEGER NOT NULL,
    fee_rate        REAL NOT NULL,
    min_size        REAL NOT NULL,              -- shares
    max_spread      REAL NOT NULL,              -- USDC from the midpoint
    rate_per_day    REAL NOT NULL,              -- current reward pool, USD
    est_reward      REAL NOT NULL,              -- per day, at selection
    est_adverse     REAL NOT NULL,              -- per day, at selection
    status          TEXT NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'closing', 'done')),
    close_after     INTEGER,                    -- stop quoting from here on
    exit_reason     TEXT,
    entered_at      INTEGER NOT NULL,
    done_at         INTEGER,
    inventory       REAL NOT NULL DEFAULT 0,    -- shares, negative = short
    cash            REAL NOT NULL DEFAULT 0,    -- trading cash flow after fees
    fees_usd        REAL NOT NULL DEFAULT 0,
    reward_usd      REAL NOT NULL DEFAULT 0,
    inventory_value REAL NOT NULL DEFAULT 0,    -- liquidation value
    minutes         INTEGER NOT NULL DEFAULT 0, -- book samples processed
    scored_minutes  INTEGER NOT NULL DEFAULT 0  -- samples that earned rewards
);
CREATE INDEX idx_mm_markets_status ON mm_markets (status);

CREATE TABLE mm_fills (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    market_id INTEGER NOT NULL REFERENCES mm_markets (id) ON DELETE CASCADE,
    ts        INTEGER NOT NULL,
    kind      TEXT NOT NULL,    -- print, queue, swept, crossed, exit, resolution
    buy       INTEGER NOT NULL,
    price     REAL NOT NULL,
    shares    REAL NOT NULL,
    fee_usd   REAL NOT NULL
);
CREATE INDEX idx_mm_fills_market ON mm_fills (market_id, ts);

-- Cumulative figures of each market at the end of each UTC day.
CREATE TABLE mm_days (
    market_id  INTEGER NOT NULL REFERENCES mm_markets (id) ON DELETE CASCADE,
    day        INTEGER NOT NULL,        -- days since the epoch
    reward_usd REAL NOT NULL,
    net_usd    REAL NOT NULL,           -- rewards + cash + inventory value
    minutes    INTEGER NOT NULL,
    PRIMARY KEY (market_id, day)
);
