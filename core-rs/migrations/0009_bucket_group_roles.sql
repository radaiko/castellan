-- Castellan core schema: per-bucket group roles.
-- Effective bucket access for a non-admin is the highest role held either
-- directly on the bucket (bucket_user_roles) or through any group the user
-- belongs to (bucket_group_roles + group_members); interacter > viewer > none.
-- Roles still never inherit from parent buckets. Existing sessions, data and
-- direct bucket roles are preserved; no existing grants are changed.
-- Source-available, All Rights Reserved (see LICENSE).

CREATE TABLE bucket_group_roles (
    bucket_id TEXT NOT NULL REFERENCES buckets(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('viewer', 'interacter')),
    PRIMARY KEY (bucket_id, group_id)
);
CREATE INDEX idx_bucket_group_roles_group ON bucket_group_roles(group_id);
