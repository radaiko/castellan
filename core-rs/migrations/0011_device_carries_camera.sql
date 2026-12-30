-- Castellan core schema: persist whether a Home Assistant device carries a
-- camera, based on the HA entity registry rather than only on cached states.
-- This keeps the camera-device protection fail closed when a camera entity is
-- temporarily missing from /api/states. Existing devices default to 1
-- (unverified/hidden from non-admins) until a successful sync refreshes each
-- device from the entity registry; new direct rows also fail closed.
-- Source-available, All Rights Reserved (see LICENSE).

ALTER TABLE devices ADD COLUMN carries_camera INTEGER NOT NULL DEFAULT 1
    CHECK (carries_camera IN (0, 1));
