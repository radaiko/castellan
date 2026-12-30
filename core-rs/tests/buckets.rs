//! Device bucket migration tests.
//! Source-available, All Rights Reserved (see LICENSE).

use std::path::Path;

use castellan_core::db;
use castellan_core::models::UserView;
use castellan_core::visibility::{device_access, AccessLevel, UNASSIGNED_BUCKET_ID};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

const PRE_UPGRADE_TIMESTAMP: &str = "2026-01-01T00:00:00Z";

/// Build and populate a database at schema version 5 (the last migration before
/// buckets), with data shaped like a live pre-upgrade deployment: users,
/// groups, sites, present and absent devices, entities, old group device
/// grants, and a dashboard shared with a group.
async fn seeded_pre_0006_pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();

    // Apply only migrations 0001..0005 using the real embedded migration set
    // and exact checksums, then close so `db::connect` performs the upgrade.
    sqlx::migrate!("./migrations")
        .run_to(5, &pool)
        .await
        .unwrap();
    let applied: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM _sqlx_migrations WHERE version <= 5 AND success = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(applied, 5, "fixture must be at pre-0006 schema");

    let now = PRE_UPGRADE_TIMESTAMP;
    for (id, username, is_admin) in [
        ("u-admin", "admin", 1),
        ("u-alice", "alice", 0),
        ("u-bob", "bob", 0),
    ] {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) \
             VALUES (?, ?, 'not-a-hash', ?, ?, ?)",
        )
        .bind(id)
        .bind(username)
        .bind(is_admin)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (id, name) in [("g-viewers", "viewers"), ("g-family", "family")] {
        sqlx::query(
            "INSERT INTO groups (id, name, description, created_at, updated_at) \
             VALUES (?, ?, 'legacy group', ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (group_id, user_id) in [("g-viewers", "u-alice"), ("g-family", "u-bob")] {
        sqlx::query("INSERT INTO group_members (group_id, user_id, added_at) VALUES (?, ?, ?)")
            .bind(group_id)
            .bind(user_id)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (id, name) in [("s1", "Home"), ("s2", "House")] {
        sqlx::query(
            "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
             VALUES (?, ?, 'http://127.0.0.1:1', 'HA_TEST_TOKEN_ENV', ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO site_status (site_id, ok, entity_count, area_count, floor_count, last_seen_at) \
             VALUES (?, 1, 4, 1, 1, ?)",
        )
        .bind(id)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO floors (site_id, floor_id, name) VALUES ('s1', 'f1', 'Ground')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO areas (site_id, area_id, name, floor_id, floor_name) \
         VALUES ('s1', 'a1', 'Hallway', 'f1', 'Ground')",
    )
    .execute(&pool)
    .await
    .unwrap();
    // dev1 and dev2 are present, dev-absent was retained with absent = 1, and
    // dev3 lives on a second site. Old group grants cover all four devices.
    for (site_id, device_id, name, area_id) in [
        ("s1", "dev1", "Hallway light", Some("a1")),
        ("s1", "dev2", "Kitchen switch", None),
        ("s1", "dev-absent", "Old plug", None),
        ("s2", "dev3", "House sensor", None),
    ] {
        let absent = if device_id == "dev-absent" { 1 } else { 0 };
        let absent_at: Option<&str> = if absent == 1 { Some(now) } else { None };
        sqlx::query(
            "INSERT INTO devices (site_id, device_id, name, manufacturer, model, area_id, absent, absent_at) \
             VALUES (?, ?, ?, 'Test', 'Model', ?, ?, ?)",
        )
        .bind(site_id)
        .bind(device_id)
        .bind(name)
        .bind(area_id)
        .bind(absent)
        .bind(absent_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (site_id, entity_id, domain, device_id) in [
        ("s1", "light.hallway", "light", Some("dev1")),
        ("s1", "switch.kitchen", "switch", Some("dev2")),
        ("s1", "sensor.orphan", "sensor", None),
        ("s2", "sensor.temp", "sensor", Some("dev3")),
    ] {
        sqlx::query(
            "INSERT INTO entities (site_id, entity_id, domain, friendly_name, state, last_updated, device_id) \
             VALUES (?, ?, ?, ?, 'off', ?, ?)",
        )
        .bind(site_id)
        .bind(entity_id)
        .bind(domain)
        .bind(entity_id)
        .bind(now)
        .bind(device_id)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (site_id, device_id, group_id) in [
        ("s1", "dev1", "g-viewers"),
        ("s1", "dev1", "g-family"),
        ("s1", "dev2", "g-viewers"),
        ("s1", "dev-absent", "g-viewers"),
        ("s2", "dev3", "g-family"),
    ] {
        sqlx::query(
            "INSERT INTO device_group_access (site_id, device_id, group_id, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(site_id)
        .bind(device_id)
        .bind(group_id)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO dashboards (id, site_id, name, slug, html, created_by_user_id, created_at, updated_at, revision) \
         VALUES ('d1', 's1', 'Shared', 'shared', '<h1>Shared</h1><span data-castellan-entity=\"light.hallway\"></span>', 'u-admin', ?, ?, 1)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dashboard_group_access (dashboard_id, group_id) VALUES ('d1', 'g-viewers')",
    )
    .execute(&pool)
    .await
    .unwrap();

    pool.close().await;
    pool
}

fn user(id: &str, is_admin: bool) -> UserView {
    UserView {
        id: id.to_string(),
        username: id.to_string(),
        display_name: None,
        is_admin,
        is_active: true,
        kind: "adult".to_string(),
        created_at: PRE_UPGRADE_TIMESTAMP.to_string(),
        updated_at: PRE_UPGRADE_TIMESTAMP.to_string(),
        last_login_at: None,
    }
}

#[tokio::test]
async fn fresh_database_has_unassigned_system_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::connect(&dir.path().join("buckets.db")).await.unwrap();
    let bucket: Option<(String, String, i64)> =
        sqlx::query_as("SELECT id, name, is_system FROM buckets WHERE id = ?")
            .bind(UNASSIGNED_BUCKET_ID)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(
        bucket,
        Some((
            UNASSIGNED_BUCKET_ID.to_string(),
            "Unassigned".to_string(),
            1,
        ))
    );
}

#[tokio::test]
async fn populated_pre_0006_upgrade_assigns_every_device_to_unassigned_and_drops_group_grants() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    seeded_pre_0006_pool(&path).await;

    let pool = db::connect(&path).await.unwrap();

    // Migration 0006 ran on top of the populated 0001..0005 history.
    let migration_versions: Vec<(i64, i64)> =
        sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        migration_versions,
        vec![
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 1),
            (7, 1),
            (8, 1),
            (9, 1),
            (10, 1),
            (11, 1)
        ],
        "upgrade must preserve migration history and apply remaining migrations exactly once"
    );
    let bucket_group_roles_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bucket_group_roles'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        bucket_group_roles_table.as_deref(),
        Some("bucket_group_roles"),
        "migration 0009 must create bucket_group_roles on upgrade"
    );

    // Exactly the system Unassigned bucket exists, and every device (present,
    // absent, and across multiple sites) points at it.
    let buckets: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT id, name, is_system FROM buckets ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        buckets,
        vec![(
            UNASSIGNED_BUCKET_ID.to_string(),
            "Unassigned".to_string(),
            1
        )]
    );
    let devices: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT site_id, device_id, bucket_id, absent FROM devices \
         ORDER BY site_id, device_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        devices,
        vec![
            (
                "s1".to_string(),
                "dev-absent".to_string(),
                UNASSIGNED_BUCKET_ID.to_string(),
                1
            ),
            (
                "s1".to_string(),
                "dev1".to_string(),
                UNASSIGNED_BUCKET_ID.to_string(),
                0
            ),
            (
                "s1".to_string(),
                "dev2".to_string(),
                UNASSIGNED_BUCKET_ID.to_string(),
                0
            ),
            (
                "s2".to_string(),
                "dev3".to_string(),
                UNASSIGNED_BUCKET_ID.to_string(),
                0
            ),
        ],
        "all devices must be moved to Unassigned without losing absent flags"
    );
    let carries: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT site_id, device_id, carries_camera FROM devices ORDER BY site_id, device_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        carries.iter().all(|(_, _, flag)| *flag == 1),
        "migration 0011 must treat pre-existing devices as unverified/camera-carrying: {carries:?}"
    );

    // Old group device grants are deleted, not translated into bucket roles.
    let legacy_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'device_group_access'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        legacy_table, None,
        "device_group_access must be dropped by 0006"
    );
    let role_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bucket_user_roles")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        role_count, 0,
        "old group grants must not be auto-translated into bucket roles"
    );

    // Unrelated identity, inventory and dashboard data survives the upgrade.
    let counts: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM users), (SELECT COUNT(*) FROM groups), \
                (SELECT COUNT(*) FROM group_members), (SELECT COUNT(*) FROM sites), \
                (SELECT COUNT(*) FROM entities), (SELECT COUNT(*) FROM dashboards)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (3, 2, 2, 2, 4, 1));
    let dashboard_grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dashboard_group_access")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        dashboard_grants, 1,
        "existing dashboard group sharing must be preserved"
    );
    let dashboard_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('dashboards') ORDER BY cid")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        dashboard_columns.contains(&"is_public".to_string()),
        "migration 0008 must add is_public: {dashboard_columns:?}"
    );
    assert!(
        !dashboard_columns.contains(&"site_id".to_string()),
        "migration 0008 must remove dashboard site ownership: {dashboard_columns:?}"
    );
    assert!(
        dashboard_columns.contains(&"legacy_site_id".to_string())
            && dashboard_columns.contains(&"legacy_scoped".to_string()),
        "migration 0008 must preserve legacy binding scope metadata: {dashboard_columns:?}"
    );
    let (dashboard_name, dashboard_html, is_public, legacy_site_id, legacy_scoped): (
        String,
        String,
        i64,
        Option<String>,
        i64,
    ) = sqlx::query_as(
        "SELECT name, html, is_public, legacy_site_id, legacy_scoped FROM dashboards WHERE id = 'd1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dashboard_name, "Shared");
    assert_eq!(
        dashboard_html,
        "<h1>Shared</h1><span data-castellan-entity=\"light.hallway\"></span>"
    );
    assert_eq!(
        is_public, 0,
        "legacy dashboards must remain group-scoped, not become free-for-all"
    );
    assert_eq!(
        (legacy_site_id, legacy_scoped),
        (Some("s1".to_string()), 1),
        "migrated dashboards must stay pinned to their former site"
    );
    let grant: (String, String) = sqlx::query_as(
        "SELECT dashboard_id, group_id FROM dashboard_group_access WHERE dashboard_id = 'd1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grant, ("d1".to_string(), "g-viewers".to_string()));

    // The bucket column is now mandatory, and Unassigned cannot be deleted
    // while devices still reference it.
    let insert_null = sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id) \
         VALUES ('s1', 'dev-new', 'New', NULL)",
    )
    .execute(&pool)
    .await;
    assert!(
        insert_null.is_err(),
        "device insert without bucket must fail"
    );
    let update_null = sqlx::query(
        "UPDATE devices SET bucket_id = NULL WHERE site_id = 's1' AND device_id = 'dev1'",
    )
    .execute(&pool)
    .await;
    assert!(
        update_null.is_err(),
        "device update to a null bucket must fail"
    );
    let delete_system = sqlx::query("DELETE FROM buckets WHERE id = ?")
        .bind(UNASSIGNED_BUCKET_ID)
        .execute(&pool)
        .await;
    assert!(
        delete_system.is_err(),
        "Unassigned must not be deletable while devices reference it"
    );

    // Global dashboards survive deletion of the site that formerly owned them.
    sqlx::query("DELETE FROM sites WHERE id = 's1'")
        .execute(&pool)
        .await
        .unwrap();
    let remaining_dashboard: (String, String, i64, Option<String>, i64) = sqlx::query_as(
        "SELECT name, html, is_public, legacy_site_id, legacy_scoped FROM dashboards WHERE id = 'd1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining_dashboard,
        (
            "Shared".to_string(),
            "<h1>Shared</h1><span data-castellan-entity=\"light.hallway\"></span>".to_string(),
            0,
            None,
            1
        ),
        "deleting the former site clears only the FK; legacy_scoped stays set so unqualified bindings fail closed"
    );
}

#[tokio::test]
async fn pre_0006_upgrade_leaves_users_without_access_until_bucket_roles_are_assigned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade-access.db");
    seeded_pre_0006_pool(&path).await;
    let pool = db::connect(&path).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();

    let alice = user("u-alice", false);
    let bob = user("u-bob", false);
    let admin = user("u-admin", true);

    // Both non-admins still belong to their old groups, but those groups no
    // longer grant device access: every present device is Hidden until an
    // explicit bucket role exists.
    for u in [&alice, &bob] {
        for (site_id, device_id) in [("s1", "dev1"), ("s1", "dev2"), ("s2", "dev3")] {
            assert_eq!(
                device_access(&mut conn, u, site_id, device_id)
                    .await
                    .unwrap(),
                Some(AccessLevel::Hidden),
                "legacy group membership must not grant access after upgrade"
            );
        }
        assert_eq!(
            device_access(&mut conn, u, "s1", "dev-absent")
                .await
                .unwrap(),
            None,
            "absent devices remain inaccessible even with roles"
        );
    }
    for (site_id, device_id) in [("s1", "dev1"), ("s1", "dev2"), ("s2", "dev3")] {
        assert_eq!(
            device_access(&mut conn, &admin, site_id, device_id)
                .await
                .unwrap(),
            Some(AccessLevel::Control),
            "admins keep full control after upgrade"
        );
    }
    assert_eq!(
        device_access(&mut conn, &admin, "s1", "dev-absent")
            .await
            .unwrap(),
        None
    );
    // Migration 0011 leaves pre-existing devices unverified (carrying a
    // camera) so non-admins stay hidden until a successful registry refresh.
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden)
    );
    // Simulate the first successful registry refresh after the migration so
    // the bucket-role behaviour below can be tested.
    sqlx::query("UPDATE devices SET carries_camera = 0")
        .execute(&mut *conn)
        .await
        .unwrap();

    // A role on Unassigned exposes every present device placed there, across
    // sites. It does not affect other users, and an explicit role change is
    // required for control.
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES (?, ?, 'viewer')")
        .bind(UNASSIGNED_BUCKET_ID)
        .bind(&alice.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    for (site_id, device_id) in [("s1", "dev1"), ("s1", "dev2"), ("s2", "dev3")] {
        assert_eq!(
            device_access(&mut conn, &alice, site_id, device_id)
                .await
                .unwrap(),
            Some(AccessLevel::View),
            "viewer on Unassigned sees every present device in Unassigned"
        );
        assert_eq!(
            device_access(&mut conn, &bob, site_id, device_id)
                .await
                .unwrap(),
            Some(AccessLevel::Hidden),
            "one user's Unassigned role must not grant access to another user"
        );
    }
    sqlx::query(
        "UPDATE bucket_user_roles SET role = 'interacter' WHERE bucket_id = ? AND user_id = ?",
    )
    .bind(UNASSIGNED_BUCKET_ID)
    .bind(&alice.id)
    .execute(&mut *conn)
    .await
    .unwrap();
    for (site_id, device_id) in [("s1", "dev1"), ("s1", "dev2"), ("s2", "dev3")] {
        assert_eq!(
            device_access(&mut conn, &alice, site_id, device_id)
                .await
                .unwrap(),
            Some(AccessLevel::Control),
            "interacter on Unassigned controls every present device in Unassigned"
        );
    }
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev-absent")
            .await
            .unwrap(),
        None,
        "an Unassigned role still cannot reach absent devices"
    );

    sqlx::query("DELETE FROM bucket_user_roles WHERE bucket_id = ? AND user_id = ?")
        .bind(UNASSIGNED_BUCKET_ID)
        .bind(&alice.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden),
        "removing the Unassigned role hides devices again"
    );
}

#[tokio::test]
async fn effective_access_helper_is_hidden_view_control_without_inheritance() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::connect(&dir.path().join("access.db")).await.unwrap();
    let now = PRE_UPGRADE_TIMESTAMP;
    for (id, name, admin) in [("u-alice", "alice", 0), ("u-admin", "admin", 1)] {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) \
             VALUES (?, ?, 'not-a-hash', ?, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(admin)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES ('s1', 'Home', 'http://127.0.0.1:1', 'TOKEN_ENV', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    for (id, name, parent) in [
        ("b-parent", "Parent", None),
        ("b-child", "Child", Some("b-parent")),
    ] {
        sqlx::query(
            "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
             VALUES (?, ?, ?, 0, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(parent)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) \
         VALUES ('s1', 'dev1', 'Camera', 'b-child', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let user = |id: &str, admin: bool| UserView {
        id: id.to_string(),
        username: id.to_string(),
        display_name: None,
        is_admin: admin,
        is_active: true,
        kind: "adult".to_string(),
        created_at: now.to_string(),
        updated_at: now.to_string(),
        last_login_at: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    // No role -> hidden.
    assert_eq!(
        device_access(&mut conn, &user("u-alice", false), "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden)
    );
    // Parent role does not grant child access.
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b-parent', 'u-alice', 'viewer')")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &user("u-alice", false), "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden)
    );
    // Direct viewer -> View; interacter -> Control; admin -> Control.
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b-child', 'u-alice', 'viewer')")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &user("u-alice", false), "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::View)
    );
    sqlx::query("UPDATE bucket_user_roles SET role = 'interacter' WHERE bucket_id = 'b-child' AND user_id = 'u-alice'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &user("u-alice", false), "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Control)
    );
    assert_eq!(
        device_access(&mut conn, &user("u-admin", true), "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Control)
    );
    // Absent devices are never accessible, even for admins.
    sqlx::query("UPDATE devices SET absent = 1 WHERE site_id = 's1' AND device_id = 'dev1'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &user("u-admin", true), "s1", "dev1")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn bucket_group_roles_upgrade_from_0008_preserves_direct_roles_and_dashboards() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade-0009.db");
    let now = PRE_UPGRADE_TIMESTAMP;
    {
        let pool = db::connect(&path).await.unwrap();
        // Rewind the database to the pre-0009 shape while keeping earlier data.
        sqlx::query("DROP TABLE bucket_group_roles")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 9")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) \
             VALUES ('u-alice', 'alice', 'not-a-hash', 0, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
             VALUES ('b-child', 'Child', NULL, 0, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO bucket_user_roles (bucket_id, user_id, role) \
             VALUES ('b-child', 'u-alice', 'interacter')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO groups (id, name, description, created_at, updated_at) \
             VALUES ('g-one', 'One', 'first', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dashboards (id, name, slug, html, created_by_user_id, created_at, \
             updated_at, revision, is_public, legacy_site_id, legacy_scoped) \
             VALUES ('d1', 'Shared', 'shared', '<h1>Shared</h1>', 'u-alice', ?, ?, 1, 0, NULL, 0)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dashboard_group_access (dashboard_id, group_id) VALUES ('d1', 'g-one')",
        )
        .execute(&pool)
        .await
        .unwrap();
    }

    let pool = db::connect(&path).await.unwrap();
    let migrated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 9 AND success = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(migrated, 1);
    let role: String = sqlx::query_scalar(
        "SELECT role FROM bucket_user_roles WHERE bucket_id = 'b-child' AND user_id = 'u-alice'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(role, "interacter");
    let dashboard: (String, String, i64, i64) = sqlx::query_as(
        "SELECT name, html, is_public, legacy_scoped FROM dashboards WHERE id = 'd1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dashboard,
        ("Shared".to_string(), "<h1>Shared</h1>".to_string(), 0, 0)
    );
    let dashboard_grant: String =
        sqlx::query_scalar("SELECT group_id FROM dashboard_group_access WHERE dashboard_id = 'd1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(dashboard_grant, "g-one");
    let group_roles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bucket_group_roles")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(group_roles, 0, "upgrade must not invent group grants");
}

#[tokio::test]
async fn bucket_group_roles_migration_preserves_direct_roles_and_cascades() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::connect(&dir.path().join("group-roles.db"))
        .await
        .unwrap();
    let now = PRE_UPGRADE_TIMESTAMP;
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) \
         VALUES ('u-alice', 'alice', 'not-a-hash', 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sites (id, name, url, token_env, created_at, updated_at) \
         VALUES ('s1', 'Home', 'http://127.0.0.1:1', 'TOKEN_ENV', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO buckets (id, name, parent_id, is_system, created_at, updated_at) \
         VALUES ('b-child', 'Child', NULL, 0, ?, ?), ('b-empty', 'Empty', NULL, 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (site_id, device_id, name, bucket_id, carries_camera) \
         VALUES ('s1', 'dev1', 'Camera', 'b-child', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO groups (id, name, description, created_at, updated_at) \
         VALUES ('g-one', 'One', 'first', ?, ?), ('g-two', 'Two', 'second', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    // Migration 0009 table exists with cascading foreign keys to buckets/groups.
    let mut conn = pool.acquire().await.unwrap();
    let fks = sqlx::query("PRAGMA foreign_key_list(bucket_group_roles)")
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    let mut cascades = Vec::new();
    for row in fks {
        use sqlx::Row;
        cascades.push((
            row.try_get::<String, _>("table").unwrap(),
            row.try_get::<String, _>("from").unwrap(),
            row.try_get::<String, _>("on_delete").unwrap(),
        ));
    }
    cascades.sort();
    assert_eq!(
        cascades,
        vec![
            (
                "buckets".to_string(),
                "bucket_id".to_string(),
                "CASCADE".to_string()
            ),
            (
                "groups".to_string(),
                "group_id".to_string(),
                "CASCADE".to_string()
            ),
        ]
    );

    let alice = user("u-alice", false);
    // No membership -> group role does not apply.
    sqlx::query(
        "INSERT INTO bucket_group_roles (bucket_id, group_id, role) \
         VALUES ('b-child', 'g-one', 'interacter')",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden)
    );
    // Membership grants the group role immediately.
    sqlx::query(
        "INSERT INTO group_members (group_id, user_id, added_at) VALUES ('g-one', 'u-alice', ?)",
    )
    .bind(now)
    .execute(&mut *conn)
    .await
    .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Control)
    );
    // Direct viewer + group interacter -> Control (max wins).
    sqlx::query("INSERT INTO bucket_user_roles (bucket_id, user_id, role) VALUES ('b-child', 'u-alice', 'viewer')")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Control)
    );
    // Direct interacter + group viewer -> Control.
    sqlx::query("UPDATE bucket_user_roles SET role = 'interacter' WHERE bucket_id = 'b-child' AND user_id = 'u-alice'")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE bucket_group_roles SET role = 'viewer' WHERE bucket_id = 'b-child' AND group_id = 'g-one'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Control)
    );
    // Direct viewer + group viewer -> View; membership removal -> View then Hidden.
    sqlx::query("UPDATE bucket_user_roles SET role = 'viewer' WHERE bucket_id = 'b-child' AND user_id = 'u-alice'")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM group_members WHERE group_id = 'g-one' AND user_id = 'u-alice'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::View)
    );
    sqlx::query(
        "DELETE FROM bucket_user_roles WHERE bucket_id = 'b-child' AND user_id = 'u-alice'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    assert_eq!(
        device_access(&mut conn, &alice, "s1", "dev1")
            .await
            .unwrap(),
        Some(AccessLevel::Hidden)
    );

    // Group deletion cascades its bucket role rows.
    sqlx::query("INSERT INTO bucket_group_roles (bucket_id, group_id, role) VALUES ('b-child', 'g-two', 'viewer')")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM groups WHERE id = 'g-two'")
        .execute(&mut *conn)
        .await
        .unwrap();
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM bucket_group_roles WHERE bucket_id = 'b-child'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(remaining, 1, "only the surviving group role remains");

    // Bucket deletion cascades its group role rows.
    sqlx::query("INSERT INTO bucket_group_roles (bucket_id, group_id, role) VALUES ('b-empty', 'g-one', 'viewer')")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM buckets WHERE id = 'b-empty'")
        .execute(&mut *conn)
        .await
        .unwrap();
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM bucket_group_roles WHERE bucket_id = 'b-empty'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}
