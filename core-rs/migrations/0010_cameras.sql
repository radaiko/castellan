-- Castellan core schema: account kinds and per-camera access settings.
-- Indoor cameras are never visible to child/guest accounts even when selected;
-- selections are per camera and bucket/group roles never grant camera access.
-- Existing users become adults and existing camera entities get settings rows
-- with nobody selected (fail closed). Source-available, All Rights Reserved
-- (see LICENSE).

ALTER TABLE users ADD COLUMN kind TEXT NOT NULL DEFAULT 'adult'
    CHECK (kind IN ('adult', 'child', 'guest'));

CREATE TABLE cameras (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    entity_id TEXT NOT NULL CHECK (length(entity_id) BETWEEN 1 AND 255),
    device_id TEXT,
    registry_identity TEXT,
    outdoor INTEGER NOT NULL DEFAULT 0 CHECK (outdoor IN (0, 1)),
    PRIMARY KEY (site_id, entity_id)
);
CREATE INDEX idx_cameras_site_device ON cameras(site_id, device_id);

CREATE TABLE camera_selected_users (
    site_id TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    added_at TEXT NOT NULL,
    PRIMARY KEY (site_id, entity_id, user_id),
    FOREIGN KEY (site_id, entity_id)
        REFERENCES cameras(site_id, entity_id) ON DELETE CASCADE
);
CREATE INDEX idx_camera_selected_users_user ON camera_selected_users(user_id);

INSERT INTO cameras (site_id, entity_id, device_id, outdoor)
SELECT site_id, entity_id, device_id, 0
FROM entities
WHERE domain = 'camera';
