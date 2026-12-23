-- Castellan core schema: UI-managed Home Assistant tokens stored encrypted at
-- rest. `token_ciphertext` holds an AES-256-GCM box bound to the site id; the
-- key never lives in this database. `token_env` remains for legacy sites that
-- still reference an allowlisted process environment variable.
-- Source-available, All Rights Reserved (see LICENSE).

ALTER TABLE sites ADD COLUMN token_ciphertext TEXT;
ALTER TABLE sites ADD COLUMN token_stored_at TEXT;
