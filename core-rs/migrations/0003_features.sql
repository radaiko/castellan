-- Castellan core schema (feature slice): device inventory and group access,
-- sandboxed HTML dashboards, and scoped API tokens for the MCP endpoint.
-- Source-available, All Rights Reserved (see LICENSE).

ALTER TABLE entities ADD COLUMN device_id TEXT;

CREATE TABLE devices (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL CHECK (length(device_id) BETWEEN 1 AND 128),
    name TEXT,
    manufacturer TEXT,
    model TEXT,
    area_id TEXT,
    PRIMARY KEY (site_id, device_id)
);
CREATE INDEX idx_devices_site_area ON devices(site_id, area_id);

CREATE TABLE device_group_access (
    site_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    PRIMARY KEY (site_id, device_id, group_id),
    FOREIGN KEY (site_id, device_id) REFERENCES devices(site_id, device_id) ON DELETE CASCADE
);
CREATE INDEX idx_device_group_access_group ON device_group_access(group_id);
CREATE INDEX idx_device_group_access_device ON device_group_access(site_id, device_id);

CREATE TABLE dashboards (
    id TEXT PRIMARY KEY,
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 80),
    slug TEXT NOT NULL UNIQUE CHECK (length(slug) BETWEEN 1 AND 80),
    html TEXT NOT NULL CHECK (length(html) BETWEEN 1 AND 1000000),
    created_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1)
);
CREATE INDEX idx_dashboards_site ON dashboards(site_id);

CREATE TABLE dashboard_group_access (
    dashboard_id TEXT NOT NULL REFERENCES dashboards(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (dashboard_id, group_id)
);
CREATE INDEX idx_dashboard_group_access_group ON dashboard_group_access(group_id);

CREATE TABLE api_tokens (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 80),
    token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
    scopes TEXT NOT NULL,
    created_at TEXT NOT NULL,
    last_used_at TEXT,
    revoked_at TEXT
);
CREATE INDEX idx_api_tokens_user ON api_tokens(user_id);
