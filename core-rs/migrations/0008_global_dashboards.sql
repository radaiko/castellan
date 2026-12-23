-- Castellan core schema: dashboards are global across sites and can be shared
-- with all active users (free for all) in addition to selected groups.
--
-- Existing dashboards were owned by a site. Their unqualified live bindings
-- must keep targeting that original site (including after the entity disappears,
-- permissions change, HTML is edited, or the site is deleted). legacy_site_id
-- records the former owner; legacy_scoped stays 1 even if the FK's ON DELETE
-- SET NULL clears the id, so resolution fails closed instead of falling back
-- to another site. New dashboards default to legacy_scoped = 0 (global).
-- Source-available, All Rights Reserved (see LICENSE).

CREATE TABLE dashboard_group_access_backup AS
SELECT dashboard_id, group_id FROM dashboard_group_access;

CREATE TABLE dashboards_new (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 80),
    slug TEXT NOT NULL UNIQUE CHECK (length(slug) BETWEEN 1 AND 80),
    html TEXT NOT NULL CHECK (length(html) BETWEEN 1 AND 1000000),
    created_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
    is_public INTEGER NOT NULL DEFAULT 0 CHECK (is_public IN (0, 1)),
    legacy_site_id TEXT REFERENCES sites(id) ON DELETE SET NULL,
    legacy_scoped INTEGER NOT NULL DEFAULT 0 CHECK (legacy_scoped IN (0, 1))
);

INSERT INTO dashboards_new
    (id, name, slug, html, created_by_user_id, created_at, updated_at, revision,
     is_public, legacy_site_id, legacy_scoped)
SELECT id, name, slug, html, created_by_user_id, created_at, updated_at, revision,
       0, site_id, 1
FROM dashboards;

DROP TABLE dashboard_group_access;
DROP TABLE dashboards;
ALTER TABLE dashboards_new RENAME TO dashboards;

CREATE TABLE dashboard_group_access (
    dashboard_id TEXT NOT NULL REFERENCES dashboards(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (dashboard_id, group_id)
);
INSERT INTO dashboard_group_access (dashboard_id, group_id)
SELECT dashboard_id, group_id FROM dashboard_group_access_backup;
DROP TABLE dashboard_group_access_backup;
CREATE INDEX idx_dashboard_group_access_group ON dashboard_group_access(group_id);
