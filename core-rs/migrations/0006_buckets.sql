-- Castellan core schema: nested device buckets and explicit per-bucket roles.
-- Roles do not inherit from parent buckets; every device belongs to exactly one
-- bucket and unassigned users see nothing. Existing group-based device grants
-- are intentionally not migrated: an admin assigns every device by hand.
-- Source-available, All Rights Reserved (see LICENSE).

CREATE TABLE buckets (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE
        CHECK (length(trim(name)) BETWEEN 1 AND 80),
    parent_id TEXT REFERENCES buckets(id) ON DELETE RESTRICT,
    is_system INTEGER NOT NULL DEFAULT 0 CHECK (is_system IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (parent_id IS NULL OR parent_id <> id)
);
CREATE INDEX idx_buckets_parent ON buckets(parent_id);

INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at)
VALUES (
    '00000000-0000-0000-0000-000000000001',
    'Unassigned',
    NULL,
    1,
    '1970-01-01T00:00:00Z',
    '1970-01-01T00:00:00Z'
);

CREATE TABLE bucket_user_roles (
    bucket_id TEXT NOT NULL REFERENCES buckets(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('viewer', 'interacter')),
    PRIMARY KEY (bucket_id, user_id)
);
CREATE INDEX idx_bucket_user_roles_user ON bucket_user_roles(user_id);

ALTER TABLE devices ADD COLUMN bucket_id TEXT REFERENCES buckets(id) ON DELETE RESTRICT;
UPDATE devices SET bucket_id = '00000000-0000-0000-0000-000000000001';

CREATE TRIGGER devices_bucket_required_insert
BEFORE INSERT ON devices
WHEN NEW.bucket_id IS NULL
BEGIN
    SELECT RAISE(ABORT, 'device bucket is required');
END;

CREATE TRIGGER devices_bucket_required_update
BEFORE UPDATE OF bucket_id ON devices
WHEN NEW.bucket_id IS NULL
BEGIN
    SELECT RAISE(ABORT, 'device bucket is required');
END;

DROP TABLE device_group_access;
