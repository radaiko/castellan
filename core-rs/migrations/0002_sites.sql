-- Castellan core schema (M0 Rust port): sites, status, cached HA inventory.
-- Source-available, All Rights Reserved (see LICENSE).

CREATE TABLE sites (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK (length(trim(name)) BETWEEN 1 AND 80),
    url TEXT NOT NULL CHECK (length(url) BETWEEN 1 AND 300),
    -- Name of the environment variable holding the HA token. Never the token.
    token_env TEXT NOT NULL CHECK (length(token_env) BETWEEN 1 AND 80),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    -- Bumped on every site PATCH so an in-flight sync for an older
    -- configuration cannot overwrite the status or inventory of the new one.
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1)
);

CREATE TABLE site_status (
    site_id TEXT PRIMARY KEY REFERENCES sites(id) ON DELETE CASCADE,
    ok INTEGER NOT NULL DEFAULT 0 CHECK (ok IN (0, 1)),
    ha_version TEXT,
    location_name TEXT,
    entity_count INTEGER NOT NULL DEFAULT 0 CHECK (entity_count >= 0),
    unavailable_count INTEGER NOT NULL DEFAULT 0 CHECK (unavailable_count >= 0),
    area_count INTEGER NOT NULL DEFAULT 0 CHECK (area_count >= 0),
    floor_count INTEGER NOT NULL DEFAULT 0 CHECK (floor_count >= 0),
    last_seen_at TEXT,
    error TEXT
);

CREATE TABLE floors (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    floor_id TEXT NOT NULL CHECK (length(floor_id) BETWEEN 1 AND 128),
    name TEXT,
    PRIMARY KEY (site_id, floor_id)
);

CREATE TABLE areas (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    area_id TEXT NOT NULL CHECK (length(area_id) BETWEEN 1 AND 128),
    name TEXT,
    floor_id TEXT,
    floor_name TEXT,
    PRIMARY KEY (site_id, area_id)
);

CREATE TABLE entities (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    entity_id TEXT NOT NULL CHECK (length(entity_id) BETWEEN 1 AND 255),
    domain TEXT NOT NULL CHECK (length(domain) BETWEEN 1 AND 64),
    friendly_name TEXT,
    state TEXT,
    area_id TEXT,
    area_name TEXT,
    floor_id TEXT,
    floor_name TEXT,
    last_updated TEXT,
    PRIMARY KEY (site_id, entity_id)
);
CREATE INDEX idx_entities_site_domain ON entities(site_id, domain);
