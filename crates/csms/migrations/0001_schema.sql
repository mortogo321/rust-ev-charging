-- PostgreSQL 18 or newer (uuidv7).
--
-- Conventions: ids are time-ordered UUIDs, so "newest first" is a primary key scan. Currents are
-- milliamperes per phase, energy is watt-hours, money is the currency's minor unit.

CREATE TYPE operator_role AS ENUM ('viewer', 'operator', 'admin');

CREATE TYPE command_state AS ENUM ('queued', 'sent', 'accepted', 'rejected', 'failed');

CREATE TYPE connector_status AS ENUM (
    'available',
    'preparing',
    'charging',
    'suspended_ev',
    'suspended_evse',
    'finishing',
    'occupied',
    'reserved',
    'unavailable',
    'faulted'
);

-- Server processes. A station belongs to the node that holds its WebSocket.
CREATE TABLE nodes (
    id uuid PRIMARY KEY,
    started_at timestamptz NOT NULL DEFAULT now(),
    heartbeat_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE operators (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    email text NOT NULL UNIQUE CHECK (email = lower(email)),
    password_hash text NOT NULL,
    role operator_role NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    failed_logins integer NOT NULL DEFAULT 0,
    locked_until timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE operator_sessions (
    -- SHA-256 of the cookie, so a leaked table does not contain usable sessions.
    token_hash bytea PRIMARY KEY,
    operator_id uuid NOT NULL REFERENCES operators ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL
);

CREATE INDEX operator_sessions_operator ON operator_sessions (operator_id);
CREATE INDEX operator_sessions_expiry ON operator_sessions (expires_at);

-- A tariff never changes once it exists; a site switches to a new one. That keeps every past
-- session priceable without copying tariffs around.
CREATE TABLE tariffs (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL UNIQUE,
    definition jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sites (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL UNIQUE,
    time_zone text NOT NULL,
    grid_limit_ma integer NOT NULL CHECK (grid_limit_ma > 0),
    tariff_id uuid REFERENCES tariffs,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE stations (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    site_id uuid NOT NULL REFERENCES sites,
    -- The last segment of the station's WebSocket URL. The character set is OCPP's identifierString.
    identity text NOT NULL UNIQUE CHECK (identity ~ '^[A-Za-z0-9*_=:+|@.-]{1,48}$'),
    -- SHA-256 is enough: station keys are 160 random bits, not passwords.
    key_hash bytea NOT NULL,
    -- OCPP security profile 3. Such a station may not fall back to its key.
    requires_certificate boolean NOT NULL DEFAULT false,
    enabled boolean NOT NULL DEFAULT true,
    max_current_ma integer NOT NULL CHECK (max_current_ma BETWEEN 6000 AND 80000),

    vendor text,
    model text,
    serial_number text,
    firmware_version text,
    ocpp_version text,
    booted_at timestamptz,

    -- Every new WebSocket session raises the epoch. Writes made on behalf of a station hold a
    -- share lock on this row and check the epoch, so a session that lost the station cannot write.
    epoch bigint NOT NULL DEFAULT 0,
    node_id uuid REFERENCES nodes,
    connected_at timestamptz,
    disconnected_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX stations_site ON stations (site_id);
CREATE INDEX stations_node ON stations (node_id) WHERE node_id IS NOT NULL;

-- RFID cards and app tokens. OCPP compares them without case, so they are stored in upper case.
CREATE TABLE tokens (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    value text NOT NULL UNIQUE CHECK (value = upper(value) AND length(value) BETWEEN 1 AND 36),
    label text NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE commands (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    station_id uuid NOT NULL REFERENCES stations ON DELETE CASCADE,
    -- NULL for the platform's own commands, such as load balancing.
    requested_by uuid REFERENCES operators ON DELETE SET NULL,
    request jsonb NOT NULL,
    state command_state NOT NULL DEFAULT 'queued',
    -- What the station answered, or why there is no answer.
    response jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    sent_at timestamptz,
    finished_at timestamptz
);

CREATE INDEX commands_station ON commands (station_id, id DESC);
CREATE INDEX commands_open ON commands (station_id, id) WHERE state IN ('queued', 'sent');

CREATE TABLE evses (
    station_id uuid NOT NULL REFERENCES stations ON DELETE CASCADE,
    evse_id integer NOT NULL CHECK (evse_id > 0),
    -- Upper bound on the current the EVSE may be drawing right now. It rises when a higher limit is
    -- sent and falls only when the station confirms a lower one.
    granted_ma integer NOT NULL CHECK (granted_ma > 0),
    -- The station confirmed the default limit that applies whenever no session has its own.
    default_confirmed boolean NOT NULL DEFAULT false,
    -- The limit change the station has not answered yet.
    limit_command_id uuid REFERENCES commands ON DELETE SET NULL,
    -- After a refused or unanswered change, no new one is sent before this time.
    limit_retry_at timestamptz,
    PRIMARY KEY (station_id, evse_id)
);

-- Deleting a command has to find the EVSE that refers to it.
CREATE INDEX evses_limit_command ON evses (limit_command_id) WHERE limit_command_id IS NOT NULL;

CREATE TABLE connectors (
    station_id uuid NOT NULL,
    evse_id integer NOT NULL,
    connector_id integer NOT NULL CHECK (connector_id > 0),
    status connector_status NOT NULL,
    error text,
    changed_at timestamptz NOT NULL,
    PRIMARY KEY (station_id, evse_id, connector_id),
    FOREIGN KEY (station_id, evse_id) REFERENCES evses ON DELETE CASCADE
);

CREATE TABLE sessions (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    station_id uuid NOT NULL REFERENCES stations,
    evse_id integer NOT NULL,
    connector_id integer,
    -- What identifies the start at the station, so a repeated message finds the same session: the
    -- transaction id in OCPP 2.0.1; connector, register and time of the start in 1.6.
    reference text NOT NULL,
    -- OCPP 1.6 wants an integer transaction id chosen by the server.
    number integer GENERATED ALWAYS AS IDENTITY UNIQUE,
    token_id uuid REFERENCES tokens ON DELETE SET NULL,
    tariff_id uuid REFERENCES tariffs,
    started_at timestamptz NOT NULL,
    ended_at timestamptz,
    stop_reason text,
    -- Energy registers. The start is unknown until the station sends its first reading.
    meter_start_wh bigint,
    meter_wh bigint,
    power_w integer,
    soc_percent smallint,
    metered_at timestamptz,
    bill jsonb,
    UNIQUE (station_id, reference),
    CHECK (ended_at >= started_at)
);

CREATE UNIQUE INDEX sessions_active ON sessions (station_id, evse_id) WHERE ended_at IS NULL;
CREATE INDEX sessions_station ON sessions (station_id, id DESC);
CREATE INDEX sessions_ended ON sessions (ended_at);

-- OCPP 2.0.1 transactions without an EVSE: the driver presented a card, but has not plugged in yet.
-- The station names the card only once, so it is kept here until the session can start.
CREATE TABLE pending_transactions (
    station_id uuid NOT NULL REFERENCES stations ON DELETE CASCADE,
    reference text NOT NULL,
    token_id uuid REFERENCES tokens ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (station_id, reference)
);

-- Time a vehicle was plugged in without taking energy, for parking fees.
CREATE TABLE session_idle (
    session_id uuid NOT NULL REFERENCES sessions ON DELETE CASCADE,
    from_at timestamptz NOT NULL,
    to_at timestamptz,
    PRIMARY KEY (session_id, from_at)
);

CREATE TABLE meter_values (
    session_id uuid NOT NULL REFERENCES sessions ON DELETE CASCADE,
    sampled_at timestamptz NOT NULL,
    energy_wh bigint,
    power_w integer,
    current_ma integer,
    soc_percent smallint,
    PRIMARY KEY (session_id, sampled_at)
);

-- What happened, for the activity feed, the audit trail and webhooks.
CREATE TABLE events (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind text NOT NULL,
    at timestamptz NOT NULL DEFAULT now(),
    station_id uuid REFERENCES stations ON DELETE CASCADE,
    session_id uuid REFERENCES sessions ON DELETE CASCADE,
    operator_id uuid REFERENCES operators ON DELETE SET NULL,
    data jsonb NOT NULL DEFAULT '{}'
);

CREATE INDEX events_station ON events (station_id, id DESC) WHERE station_id IS NOT NULL;
CREATE INDEX events_at ON events (at);
CREATE INDEX events_kind ON events (kind, id DESC);

CREATE TABLE webhooks (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    url text NOT NULL,
    event_kinds text[] NOT NULL CHECK (cardinality(event_kinds) > 0),
    enabled boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Written in the same transaction as the event, so neither exists without the other.
CREATE TABLE webhook_deliveries (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    webhook_id uuid NOT NULL REFERENCES webhooks ON DELETE CASCADE,
    event_id bigint NOT NULL REFERENCES events ON DELETE CASCADE,
    attempts integer NOT NULL DEFAULT 0,
    -- NULL once delivered or given up.
    next_attempt_at timestamptz DEFAULT now(),
    delivered_at timestamptz,
    error text
);

CREATE INDEX webhook_deliveries_due ON webhook_deliveries (webhook_id, next_attempt_at)
    WHERE next_attempt_at IS NOT NULL;
CREATE INDEX webhook_deliveries_webhook ON webhook_deliveries (webhook_id, id DESC);
CREATE INDEX webhook_deliveries_event ON webhook_deliveries (event_id);
