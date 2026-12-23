-- Castellan core schema: fail-closed absent-device tracking.
-- Devices missing from a Home Assistant registry are retained (with their
-- grants) and marked absent instead of being deleted/cascading access.
-- Source-available, All Rights Reserved (see LICENSE).

ALTER TABLE devices ADD COLUMN absent INTEGER NOT NULL DEFAULT 0 CHECK (absent IN (0, 1));
ALTER TABLE devices ADD COLUMN absent_at TEXT;
CREATE INDEX idx_devices_site_absent ON devices(site_id, absent);
