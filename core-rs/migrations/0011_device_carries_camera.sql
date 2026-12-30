-- Castellan core schema: persist whether a Home Assistant device carries a
-- camera, based on the HA entity registry rather than only on cached states.
-- This keeps the camera-device protection fail closed when a camera entity is
-- temporarily missing from /api/states. Existing camera entities backfill the
-- flag; the next sync refreshes it from the entity registry. Source-available,
-- All Rights Reserved (see LICENSE).

ALTER TABLE devices ADD COLUMN carries_camera INTEGER NOT NULL DEFAULT 0
    CHECK (carries_camera IN (0, 1));

UPDATE devices SET carries_camera = 1
WHERE EXISTS (
    SELECT 1 FROM entities e
    WHERE e.site_id = devices.site_id
      AND e.device_id = devices.device_id
      AND e.domain = 'camera'
);
