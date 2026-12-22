-- Castellan core schema: monotonic per-account security version bumped on
-- password changes/resets and role/activation transitions. Authentication
-- revalidation checks the live value inside the mutation transaction so a
-- request authenticated before a security event cannot commit after it.
-- Source-available, All Rights Reserved (see LICENSE).

ALTER TABLE users ADD COLUMN security_version INTEGER NOT NULL DEFAULT 1
    CHECK (security_version >= 1);
