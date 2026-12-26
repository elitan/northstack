//! End-to-end tests for the embedded `/_admin` ops UI and API.

use std::time::Duration;

use northstack::testing::{Client, db};
use northstack::{
    Admin, App, Auth, AuthSession, BackupConfig, Cron, Email, Files, Job, Jobs, Mailer,
    PutFileOptions, Storage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteOperation, SqlitePoolOptions};
use tokio_util::sync::CancellationToken;

static NONE: Migrator = Migrator::DEFAULT;

#[derive(Serialize, Deserialize)]
struct DemoJob {
    n: i32,
}
impl Job for DemoJob {
    const KIND: &'static str = "demo.job";
    const MAX_ATTEMPTS: i32 = 1;
}

#[tokio::test]
async fn admin_is_fail_closed_and_supports_token_and_user_predicate() {
    let db = db(&NONE).await;
    let pool = db.pool();

    // Fail-closed with no token / predicate.
    let closed_router =
        App::<()>::new()
            .admin(Admin::default())
            .router((), pool.clone(), Duration::from_secs(30));
    let anon = Client::new(closed_router);
    assert_eq!(anon.get("/_admin").await.0, 200);
    assert_eq!(anon.get("/_admin/api/overview").await.0, 401);

    // Token auth (cookie login + Bearer) and AuthUser predicate.
    let app = App::<()>::new().auth(Auth::new().organizations()).admin(
        Admin::default()
            .token("super-secret")
            .allow(|u| u.email == "boss@example.com"),
    );
    let router = app.router((), pool.clone(), Duration::from_secs(30));

    // Wrong token fails.
    let c = Client::new(router.clone());
    assert_eq!(
        c.post_raw("/_admin/api/login", br#"{"token":"nope"}"#.to_vec())
            .await
            .0,
        401
    );
    assert_eq!(c.get("/_admin/api/overview").await.0, 401);

    // Cookie login succeeds.
    assert_eq!(
        c.post_raw("/_admin/api/login", br#"{"token":"super-secret"}"#.to_vec())
            .await
            .0,
        200
    );
    assert_eq!(c.get("/_admin/api/overview").await.0, 200);

    // Bearer header succeeds on a fresh client.
    let bearer = Client::new(router.clone()).with_header("authorization", "Bearer super-secret");
    assert_eq!(bearer.get("/_admin/api/overview").await.0, 200);

    // Non-admin user is rejected; boss@example.com is authorized.
    let regular = Client::new(router.clone());
    let _: AuthSession = regular
        .call(
            "auth.signup",
            &json!({ "email": "user@example.com", "password": "password123" }),
        )
        .await
        .unwrap();
    assert_eq!(regular.get("/_admin/api/overview").await.0, 401);

    let boss = Client::new(router);
    let _: AuthSession = boss
        .call(
            "auth.signup",
            &json!({ "email": "boss@example.com", "password": "password123" }),
        )
        .await
        .unwrap();
    assert_eq!(boss.get("/_admin/api/overview").await.0, 200);
}

#[tokio::test]
async fn admin_manages_jobs_cron_users_orgs_emails_and_backups() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let dir = std::env::temp_dir().join(format!(
        "northstack-admin-backup-{}",
        northstack::uuid::Uuid::new_v4()
    ));

    let app = App::<()>::new()
        .auth(Auth::new().organizations())
        .mailer(Mailer::capture("ops@example.com"))
        .backups(BackupConfig::new(Storage::local(&dir)).no_schedule())
        .jobs(Jobs::new().register(|_s: (), j: DemoJob| async move {
            if j.n < 0 {
                anyhow::bail!("negative not allowed")
            }
            Ok(())
        }))
        .cron(Cron::new().add("demo.tick", "0 0 * * * *", |_| DemoJob { n: 1 }))
        .admin(Admin::default().token("tok"));
    let router = app.router((), pool.clone(), Duration::from_secs(30));

    let admin = Client::new(router.clone()).with_header("authorization", "Bearer tok");
    let user = Client::new(router);

    // Create a user, an org, a captured email, and a dead job.
    let _: AuthSession = user
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123", "name": "Alice" }),
        )
        .await
        .unwrap();
    let _: northstack::AuthOrg = user
        .call("orgs.create", &json!({ "name": "Acme" }))
        .await
        .unwrap();
    northstack::mail::enqueue(&pool, Email::new("alice@example.com", "Hi", "body"))
        .await
        .unwrap();
    let dead_id = northstack::enqueue(&pool, &DemoJob { n: -1 })
        .await
        .unwrap();
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 2);

    // Overview reflects counts.
    let (status, body) = admin.get("/_admin/api/overview").await;
    assert_eq!(status, 200);
    let ov: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(ov["jobCounts"]["dead"], 1);
    assert_eq!(ov["usersCount"], 1);
    assert_eq!(ov["orgsCount"], 1);
    assert_eq!(ov["emailsCount"], 1);
    assert_eq!(ov["filesCount"], 0);
    assert_eq!(ov["backupsEnabled"], true);
    assert_eq!(ov["cronEntries"][0]["name"], "demo.tick");
    assert_eq!(ov["cronEntries"][0]["expr"], "0 0 * * * *");
    assert!(!ov["recentJobs"].as_array().unwrap().is_empty());

    // Cron details, files list, and org members endpoints work.
    let (status, body) = admin.get("/_admin/api/cron/details").await;
    assert_eq!(status, 200);
    let cron_details: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(cron_details[0]["kind"], "demo.job");
    assert!(cron_details[0]["nextRunAt"].is_string());

    let (status, body) = admin.get("/_admin/api/files").await;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!([]));

    // Users endpoint never leaks password_hash.
    let (status, body) = admin.get("/_admin/api/users").await;
    assert_eq!(status, 200);
    let raw = String::from_utf8(body).unwrap();
    assert!(raw.contains("alice@example.com"));
    assert!(!raw.contains("passwordHash") && !raw.contains("argon2"));

    // Orgs and captured mailbox list cleanly.
    let (status, body) = admin.get("/_admin/api/orgs").await;
    assert_eq!(status, 200);
    let orgs: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(orgs[0]["slug"], "acme");
    assert_eq!(orgs[0]["memberCount"], 1);
    let org_id = orgs[0]["id"].as_str().unwrap();
    let (status, body) = admin
        .get(&format!("/_admin/api/orgs/{org_id}/members"))
        .await;
    assert_eq!(status, 200);
    let members: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(members[0]["email"], "alice@example.com");
    assert_eq!(members[0]["role"], "owner");

    let (status, body) = admin.get("/_admin/api/emails").await;
    assert_eq!(status, 200);
    let emails: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(emails[0]["subject"], "Hi");

    // Retry dead job resets it to queued.
    let (status, _) = admin
        .post_raw(&format!("/_admin/api/jobs/{dead_id}/retry"), vec![])
        .await;
    assert_eq!(status, 200);
    let (status, body) = admin.get("/_admin/api/jobs?status=queued").await;
    assert_eq!(status, 200);
    let queued: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(queued.as_array().unwrap().len(), 1);
    assert_eq!(queued[0]["id"], dead_id);

    // Fire cron entry immediately.
    let (status, body) = admin
        .post_raw("/_admin/api/cron/demo.tick/fire", vec![])
        .await;
    assert_eq!(status, 200);
    let fired: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(fired["enqueued"], true);

    // Run backup on demand.
    let (status, body) = admin.post_raw("/_admin/api/backups/run", vec![]).await;
    assert_eq!(status, 200);
    let rec: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rec["status"], "ok");
    assert!(rec["sizeBytes"].as_i64().unwrap() > 0);

    let (status, body) = admin.get("/_admin/api/backups").await;
    assert_eq!(status, 200);
    let backups: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(backups["history"].as_array().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_manages_user_and_org_lifecycle_block_impersonate_delete() {
    let db = db(&NONE).await;
    let pool = db.pool();

    let app = App::<()>::new()
        .auth(Auth::new().organizations())
        .admin(Admin::default().token("tok"));
    let router = app.router((), pool.clone(), Duration::from_secs(30));

    let admin = Client::new(router.clone()).with_header("authorization", "Bearer tok");
    let alice = Client::new(router.clone());
    let bob = Client::new(router.clone());

    let alice_sess: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123", "name": "Alice" }),
        )
        .await
        .unwrap();
    let bob_sess: AuthSession = bob
        .call(
            "auth.signup",
            &json!({ "email": "bob@example.com", "password": "password123", "name": "Bob" }),
        )
        .await
        .unwrap();
    let org: northstack::AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Acme Corp" }))
        .await
        .unwrap();

    // Detail endpoint returns sessions, orgs, and impersonate capability.
    let (status, body) = admin
        .get(&format!("/_admin/api/users/{}", alice_sess.user.id))
        .await;
    assert_eq!(status, 200);
    let detail: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(detail["user"]["sessionCount"], 1);
    assert_eq!(detail["orgs"][0]["orgSlug"], "acme-corp");
    assert_eq!(detail["canImpersonate"], true);

    // Update user name & email.
    let (status, body) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/update", alice_sess.user.id),
            serde_json::to_vec(&json!({ "name": "Alice L.", "email": "alice.new@example.com" }))
                .unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let updated: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(updated["name"], "Alice L.");
    assert_eq!(updated["email"], "alice.new@example.com");

    // Block user immediately revokes sessions and blocks login + impersonation.
    let (status, _) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/block", alice_sess.user.id),
            serde_json::to_vec(&json!({ "reason": "abuse" })).unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let me_after_block: Option<AuthSession> = alice.call("auth.me", &()).await.unwrap();
    assert!(me_after_block.is_none());
    let login_err = alice
        .call::<_, AuthSession>(
            "auth.login",
            &json!({ "email": "alice.new@example.com", "password": "password123" }),
        )
        .await
        .unwrap_err();
    assert_eq!(login_err.code, northstack::ErrorCode::Forbidden);
    let (status, _) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/impersonate", alice_sess.user.id),
            vec![],
        )
        .await;
    assert_eq!(status, 403);

    // Unblock restores login and impersonation.
    let (status, _) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/unblock", alice_sess.user.id),
            vec![],
        )
        .await;
    assert_eq!(status, 200);

    let imp = Client::new(router.clone()).with_header("authorization", "Bearer tok");
    let (status, _) = imp
        .post_raw(
            &format!("/_admin/api/users/{}/impersonate", alice_sess.user.id),
            vec![],
        )
        .await;
    assert_eq!(status, 200);
    let imp_me: Option<AuthSession> = imp.call("auth.me", &()).await.unwrap();
    assert_eq!(imp_me.unwrap().user.id, alice_sess.user.id);

    // Revoke sessions logs out impersonated session too.
    let (status, body) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/revoke-sessions", alice_sess.user.id),
            vec![],
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["revoked"],
        1
    );
    assert!(
        imp.call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );

    // Org management: rename, add Bob, promote Bob to admin, remove Bob, delete org.
    let (status, body) = admin
        .post_raw(
            &format!("/_admin/api/orgs/{}/update", org.id),
            serde_json::to_vec(&json!({ "name": "Acme Labs", "slug": "Acme Labs!" })).unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let updated_org: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(updated_org["name"], "Acme Labs");
    assert_eq!(updated_org["slug"], "acme-labs");

    let (status, _) = admin
        .post_raw(
            &format!("/_admin/api/orgs/{}/members", org.id),
            serde_json::to_vec(&json!({ "email": "bob@example.com", "role": "member" })).unwrap(),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _) = admin
        .post_raw(
            &format!(
                "/_admin/api/orgs/{}/members/{}/role",
                org.id, bob_sess.user.id
            ),
            serde_json::to_vec(&json!({ "role": "admin" })).unwrap(),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _) = admin
        .post_raw(
            &format!(
                "/_admin/api/orgs/{}/members/{}/remove",
                org.id, bob_sess.user.id
            ),
            vec![],
        )
        .await;
    assert_eq!(status, 200);

    let (status, _) = admin
        .post_raw(&format!("/_admin/api/orgs/{}/delete", org.id), vec![])
        .await;
    assert_eq!(status, 200);

    // Delete user.
    let (status, _) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/delete", bob_sess.user.id),
            vec![],
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = admin
        .get(&format!("/_admin/api/users/{}", bob_sess.user.id))
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn admin_create_users_and_orgs() {
    let db = db(&NONE).await;
    let router = App::<()>::new()
        .auth(Auth::new().organizations())
        .admin(Admin::default().token("tok"))
        .router((), db.pool(), Duration::from_secs(5));

    let admin = Client::new(router.clone()).with_header("authorization", "Bearer tok");

    // Create a user with password and verify they can log in via auth.login.
    let (status, body) = admin
        .post_raw(
            "/_admin/api/users",
            serde_json::to_vec(&json!({
                "email": "  Dana@Example.COM ",
                "name": "Dana Lin",
                "password": "password-1234"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let dana: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(dana["email"], "dana@example.com");
    assert_eq!(dana["name"], "Dana Lin");
    assert_eq!(dana["orgCount"], 0);

    let login_client = Client::new(router.clone());
    let sess: AuthSession = login_client
        .call(
            "auth.login",
            &json!({ "email": "dana@example.com", "password": "password-1234" }),
        )
        .await
        .unwrap();
    assert_eq!(sess.user.email, "dana@example.com");

    // Duplicate email returns 409 Conflict.
    let (status, _) = admin
        .post_raw(
            "/_admin/api/users",
            serde_json::to_vec(&json!({ "email": "dana@example.com" })).unwrap(),
        )
        .await;
    assert_eq!(status, 409);

    // Create an organization with auto-slug and initial owner.
    let (status, body) = admin
        .post_raw(
            "/_admin/api/orgs",
            serde_json::to_vec(&json!({
                "name": "Orbital Systems",
                "ownerEmail": "dana@example.com"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let org: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(org["name"], "Orbital Systems");
    assert_eq!(org["slug"], "orbital-systems");
    assert_eq!(org["memberCount"], 1);
    let org_id = org["id"].as_str().unwrap().to_string();

    // Duplicate slug returns 409 Conflict.
    let (status, _) = admin
        .post_raw(
            "/_admin/api/orgs",
            serde_json::to_vec(&json!({ "name": "Other", "slug": "orbital-systems" })).unwrap(),
        )
        .await;
    assert_eq!(status, 409);

    // Missing owner returns 404 Not Found and rolls back org insert.
    let (status, _) = admin
        .post_raw(
            "/_admin/api/orgs",
            serde_json::to_vec(&json!({
                "name": "Ghost Org",
                "ownerEmail": "nobody@example.com"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, 404);
    let (status, body) = admin.get("/_admin/api/orgs").await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Create a passwordless user directly inside the new organization as admin.
    let (status, body) = admin
        .post_raw(
            "/_admin/api/users",
            serde_json::to_vec(&json!({
                "email": "evan@example.com",
                "name": "Evan",
                "orgId": org_id,
                "role": "admin"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, 200);
    let evan: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(evan["email"], "evan@example.com");
    assert_eq!(evan["orgCount"], 1);

    let (status, body) = admin
        .get(&format!("/_admin/api/orgs/{org_id}/members"))
        .await;
    assert_eq!(status, 200);
    let members: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(members.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn admin_ops_features_password_files_invites_purge_download_db_audit() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let dir = std::env::temp_dir().join(format!(
        "northstack-admin-ops-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let files_storage = Storage::local(dir.join("files"));
    let backups_storage = Storage::local(dir.join("backups"));

    let app = App::<()>::new()
        .auth(Auth::new().organizations())
        .mailer(Mailer::capture("ops@example.com"))
        .files(Files::new(files_storage.clone()))
        .backups(BackupConfig::new(backups_storage).no_schedule())
        .jobs(Jobs::new().register(|_s: (), j: DemoJob| async move {
            if j.n < 0 {
                anyhow::bail!("boom")
            }
            Ok(())
        }))
        .admin(Admin::default().token("tok"));
    let router = app.router((), pool.clone(), Duration::from_secs(30));

    let admin = Client::new(router.clone()).with_header("authorization", "Bearer tok");
    let cookie_admin = Client::new(router.clone());
    assert_eq!(
        cookie_admin
            .post_raw("/_admin/api/login", br#"{"token":"tok"}"#.to_vec())
            .await
            .0,
        200
    );

    // Overview reports canLogout=true for cookie session and false for Bearer.
    let (st, body) = cookie_admin.get("/_admin/api/overview").await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["canLogout"],
        true
    );
    let (st, body) = admin.get("/_admin/api/overview").await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["canLogout"],
        false
    );

    // 1. Set/reset user password + revokeSessions.
    let alice = Client::new(router.clone());
    let alice_sess: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "old-password1", "name": "Alice" }),
        )
        .await
        .unwrap();
    let (st, _) = admin
        .post_raw(
            &format!("/_admin/api/users/{}/password", alice_sess.user.id),
            serde_json::to_vec(&json!({ "password": "new-password99", "revokeSessions": true }))
                .unwrap(),
        )
        .await;
    assert_eq!(st, 200);
    // Existing session was revoked.
    assert!(
        alice
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );
    // Old password fails, new password succeeds.
    assert!(
        alice
            .call::<_, AuthSession>(
                "auth.login",
                &json!({ "email": "alice@example.com", "password": "old-password1" }),
            )
            .await
            .is_err()
    );
    let _: AuthSession = alice
        .call(
            "auth.login",
            &json!({ "email": "alice@example.com", "password": "new-password99" }),
        )
        .await
        .unwrap();

    // 2. Pending org invites: create via RPC, list & revoke via admin.
    let org: northstack::AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Orbit" }))
        .await
        .unwrap();
    let _: Value = alice
        .call(
            "orgs.invite",
            &json!({ "email": "invitee@example.com", "role": "member" }),
        )
        .await
        .unwrap();
    let (st, body) = admin
        .get(&format!("/_admin/api/orgs/{}/invites", org.id))
        .await;
    assert_eq!(st, 200);
    let invites: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(invites.as_array().unwrap().len(), 1);
    assert_eq!(invites[0]["email"], "invitee@example.com");
    let inv_hash = invites[0]["id"].as_str().unwrap().to_string();
    let (st, _) = admin
        .post_raw(
            &format!("/_admin/api/orgs/{}/invites/{inv_hash}/revoke", org.id),
            vec![],
        )
        .await;
    assert_eq!(st, 200);
    let (st, body) = admin
        .get(&format!("/_admin/api/orgs/{}/invites", org.id))
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 3. File visibility toggle & delete (DB + Storage blob).
    let file = northstack::files::put(
        &pool,
        &files_storage,
        b"hello world",
        "hello.txt",
        "text/plain",
        PutFileOptions {
            public: false,
            uploaded_by: Some(alice_sess.user.id),
            org_id: Some(org.id),
        },
    )
    .await
    .unwrap();
    let (st, body) = admin
        .post_raw(
            &format!("/_admin/api/files/{}/visibility", file.id),
            serde_json::to_vec(&json!({ "public": true })).unwrap(),
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["public"],
        true
    );
    let (st, _) = admin
        .post_raw(&format!("/_admin/api/files/{}/delete", file.id), vec![])
        .await;
    assert_eq!(st, 200);
    assert!(
        files_storage
            .get(&file.id.to_string())
            .await
            .unwrap()
            .is_none()
    );
    let (st, body) = admin.get("/_admin/api/files").await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 4. Bulk hygiene: purge done & dead jobs, reject invalid status; clear mailbox.
    northstack::enqueue(&pool, &DemoJob { n: 1 }).await.unwrap();
    northstack::enqueue(&pool, &DemoJob { n: -1 })
        .await
        .unwrap();
    northstack::mail::enqueue(&pool, Email::new("alice@example.com", "Welcome", "hi"))
        .await
        .unwrap();
    // Includes the org invite email job plus our 2 demo jobs and welcome email.
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 4);

    let (st, _) = admin
        .post_raw(
            "/_admin/api/jobs/purge",
            serde_json::to_vec(&json!({ "status": "running" })).unwrap(),
        )
        .await;
    assert_eq!(st, 400);
    let (st, body) = admin
        .post_raw(
            "/_admin/api/jobs/purge",
            serde_json::to_vec(&json!({ "status": "done" })).unwrap(),
        )
        .await;
    assert_eq!(st, 200);
    assert!(
        serde_json::from_slice::<Value>(&body).unwrap()["deleted"]
            .as_u64()
            .unwrap()
            >= 2
    );
    let (st, body) = admin
        .post_raw(
            "/_admin/api/jobs/purge",
            serde_json::to_vec(&json!({ "status": "dead" })).unwrap(),
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["deleted"],
        1
    );

    let (st, body) = admin.post_raw("/_admin/api/emails/clear", vec![]).await;
    assert_eq!(st, 200);
    assert!(
        serde_json::from_slice::<Value>(&body).unwrap()["deleted"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let (st, body) = admin.get("/_admin/api/emails").await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 5. Download backup snapshot returns raw SQLite file.
    let (st, body) = admin.post_raw("/_admin/api/backups/run", vec![]).await;
    assert_eq!(st, 200);
    let rec: Value = serde_json::from_slice(&body).unwrap();
    let backup_id = rec["id"].as_i64().unwrap();
    let (st, bytes) = admin
        .get(&format!("/_admin/api/backups/{backup_id}/download"))
        .await;
    assert_eq!(st, 200);
    assert!(bytes.starts_with(b"SQLite format 3\0"));

    // 6. Read-only Database Table Explorer: list tables, query with search, redact sensitive cols.
    let (st, body) = admin.get("/_admin/api/db/tables").await;
    assert_eq!(st, 200);
    let tables: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        tables
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "northstack_users" && t["isInternal"] == true)
    );

    let (st, body) = admin
        .get("/_admin/api/db/tables/northstack_users?q=alice@example.com&limit=10&offset=0")
        .await;
    assert_eq!(st, 200);
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["total"], 1);
    let cols = page["columns"].as_array().unwrap();
    let pw_idx = cols
        .iter()
        .position(|c| c["name"] == "password_hash")
        .unwrap();
    assert_eq!(cols[pw_idx]["redacted"], true);
    assert_eq!(page["rows"][0][pw_idx], "••••••••");

    let (st, _) = admin.get("/_admin/api/db/tables/does_not_exist").await;
    assert_eq!(st, 404);

    // 7. Audit / Activity Log recorded our mutating admin actions.
    let (st, body) = admin.get("/_admin/api/audit").await;
    assert_eq!(st, 200);
    let audit: Value = serde_json::from_slice(&body).unwrap();
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["action"].as_str())
        .collect();
    for expected in [
        "user.password",
        "org.invite.revoke",
        "file.visibility",
        "file.delete",
        "job.purge",
        "mailbox.clear",
        "backup.run",
    ] {
        assert!(
            actions.contains(&expected),
            "expected audit log to contain {expected}, got {actions:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The lists read from indexes. They must show exactly what sorting the whole
/// table shows, also when many rows are equally old.
#[tokio::test]
async fn admin_lists_match_plain_sorts() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let app = App::<()>::new()
        .auth(Auth::new().organizations())
        .admin(Admin::default().token("tok"));
    let admin = Client::new(app.router((), pool.clone(), Duration::from_secs(30)))
        .with_header("authorization", "Bearer tok");
    // Random ids, so they say nothing about age.
    sqlx::raw_sql(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 500)
         INSERT INTO northstack_users (id, email, password_hash, created_at)
         SELECT randomblob(16), i || '@example.com', '', '2026-01-' || printf('%02d', 1 + i * 7 % 28) || 'T00:00:00.000+00:00' FROM s;
         INSERT INTO northstack_orgs (id, name, slug, created_at)
         SELECT randomblob(16), email, email, created_at FROM northstack_users;
         INSERT INTO northstack_files (id, size_bytes, uploaded_by, created_at)
         SELECT randomblob(16), rowid, id, created_at FROM northstack_users;
         INSERT INTO northstack_jobs (kind, payload, status, max_attempts, timeout_secs, locked_until)
         SELECT 'k', '{}', CASE WHEN rowid % 3 THEN 'done' ELSE 'running' END, 3, 60,
                '2099-01-01T00:00:' || printf('%02d', rowid * 7 % 60) FROM northstack_users;",
    )
    .execute(&pool)
    .await
    .unwrap();

    for (path, plain) in [
        (
            "users",
            "SELECT lower(hex(id)) FROM northstack_users ORDER BY +created_at DESC, rowid LIMIT 200",
        ),
        (
            "orgs",
            "SELECT lower(hex(id)) FROM northstack_orgs ORDER BY +created_at DESC, rowid LIMIT 200",
        ),
        (
            "files",
            "SELECT lower(hex(id)) FROM northstack_files ORDER BY +created_at DESC, rowid LIMIT 200",
        ),
        (
            "jobs?status=running",
            "SELECT CAST(id AS TEXT) FROM northstack_jobs WHERE +status = 'running' ORDER BY id DESC LIMIT 100",
        ),
    ] {
        let expected: Vec<String> = sqlx::query_scalar(plain).fetch_all(&pool).await.unwrap();
        let (status, body) = admin.get(&format!("/_admin/api/{path}")).await;
        assert_eq!(status, 200, "{path}");
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        let ids: Vec<String> = rows
            .iter()
            .map(|r| r["id"].to_string().replace(['"', '-'], ""))
            .collect();
        assert_eq!(ids, expected, "{path}");
    }
}

async fn add_done_jobs(pool: &sqlx::SqlitePool, n: i64) {
    sqlx::query(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < $1)
         INSERT INTO northstack_jobs (kind, payload, status, max_attempts, timeout_secs, finished_at)
         SELECT 'demo.job', '{}', 'done', 5, 300, strftime('%Y-%m-%dT%H:%M:%f+00:00') FROM s",
    )
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

/// A large purge pauses between batches, so it can take longer than a request
/// may. It must still finish and be in the audit log.
#[tokio::test]
async fn job_purge_outlives_the_request_timeout() {
    let db = db(&NONE).await;
    add_done_jobs(&db, 20_000).await;
    let app = App::<()>::new().admin(Admin::default().token("tok"));
    let router = app.router((), db.pool(), Duration::from_millis(50));
    let admin = Client::new(router).with_header("authorization", "Bearer tok");

    let purge = br#"{"status":"done"}"#.to_vec();
    let (st, _) = admin.post_raw("/_admin/api/jobs/purge", purge).await;
    assert_eq!(st, 408);

    let audited = async {
        loop {
            let detail: Option<String> = sqlx::query_scalar(
                "SELECT detail FROM northstack_admin_audit WHERE action = 'job.purge'",
            )
            .fetch_optional(&*db)
            .await
            .unwrap();
            match detail {
                Some(detail) => return detail,
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    };
    let detail = tokio::time::timeout(Duration::from_secs(60), audited).await;
    assert_eq!(detail.unwrap(), "deleted 20000 done jobs");
}

#[tokio::test]
async fn job_purge_stops_on_shutdown() {
    let db = db(&NONE).await;
    add_done_jobs(&db, 5_000).await;
    // Shut down while the first batch is deleting, i.e. on its first row.
    let shutdown = CancellationToken::new();
    let on_delete = shutdown.clone();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let shutdown = on_delete.clone();
            Box::pin(async move {
                let mut conn = conn.lock_handle().await?;
                conn.set_update_hook(move |change| {
                    if change.operation == SqliteOperation::Delete {
                        shutdown.cancel();
                    }
                });
                Ok(())
            })
        })
        .connect_with((*db.connect_options()).clone())
        .await
        .unwrap();
    let app = App::<()>::new().admin(Admin::default().token("tok"));
    let router = app.router_with_shutdown((), pool.clone(), Duration::from_secs(60), shutdown);
    let admin = Client::new(router).with_header("authorization", "Bearer tok");

    let purge = br#"{"status":"done"}"#.to_vec();
    let (st, body) = admin.post_raw("/_admin/api/jobs/purge", purge).await;
    assert_eq!(st, 200);
    let deleted = serde_json::from_slice::<Value>(&body).unwrap()["deleted"]
        .as_i64()
        .unwrap();
    assert!((1..=1_000).contains(&deleted), "deleted {deleted}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_jobs")
        .fetch_one(&*db)
        .await
        .unwrap();
    assert_eq!(left, 5_000 - deleted);
    pool.close().await;
}
