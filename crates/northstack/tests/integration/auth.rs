//! End-to-end tests for built-in authentication through the real HTTP router.

use std::time::Duration;

use northstack::testing::{Client, TestDb, db};
use northstack::{
    App, Auth, AuthOrg, AuthSession, AuthUser, Ctx, ErrorCode, OrgInvite, OrgMember, OrgRole, Rpc,
    RpcResult,
};
use serde_json::json;
use sqlx::migrate::Migrator;

static NONE: Migrator = Migrator::DEFAULT;

async fn secret(ctx: Ctx<()>, _input: ()) -> RpcResult<AuthUser> {
    ctx.require_user()
}

async fn whoami(ctx: Ctx<()>, _input: ()) -> RpcResult<Option<AuthUser>> {
    Ok(ctx.user())
}

async fn active_org(ctx: Ctx<()>, _input: ()) -> RpcResult<AuthOrg> {
    ctx.require_org()
}

async fn admin_only(ctx: Ctx<()>, _input: ()) -> RpcResult<AuthOrg> {
    let org = ctx.require_org()?;
    org.require_role(OrgRole::Admin)?;
    Ok(org)
}

async fn setup_with(auth: Auth) -> (TestDb, axum::Router, Client) {
    let db = db(&NONE).await;
    let app = App::new().auth(auth).rpc(
        Rpc::new()
            .query("app.secret", secret)
            .query("app.whoami", whoami)
            .query("app.activeOrg", active_org)
            .query("app.adminOnly", admin_only),
    );
    let router = app.router((), db.pool(), Duration::from_secs(30));
    let client = Client::new(router.clone());
    (db, router, client)
}

#[tokio::test]
async fn signup_me_protected_logout_login() {
    let (db, _router, client) = setup_with(Auth::new()).await;

    // Unauthenticated before signup.
    let me: Option<AuthSession> = client.call("auth.me", &()).await.unwrap();
    assert!(me.is_none());
    let err = client
        .call::<_, AuthUser>("app.secret", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthorized);

    // Signup creates user, normalizes email, and sets session cookie.
    let session: AuthSession = client
        .call(
            "auth.signup",
            &json!({ "email": "  Alice@Example.COM ", "password": "correct-horse", "name": " Alice " }),
        )
        .await
        .unwrap();
    assert_eq!(session.user.email, "alice@example.com");
    assert_eq!(session.user.name, "Alice");

    // Subsequent calls are authenticated via cookie jar.
    let me: Option<AuthSession> = client.call("auth.me", &()).await.unwrap();
    assert_eq!(me, Some(session.clone()));
    let user: AuthUser = client.call("app.secret", &()).await.unwrap();
    assert_eq!(user.id, session.user.id);

    // Password is stored hashed (Argon2id), never plaintext.
    let stored_hash: String =
        sqlx::query_scalar("SELECT password_hash FROM northstack_users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&*db)
            .await
            .unwrap();
    assert!(stored_hash.starts_with("$argon2id$"), "{stored_hash}");

    // Logout deletes session and clears cookie.
    let (): () = client.call("auth.logout", &()).await.unwrap();
    let me: Option<AuthSession> = client.call("auth.me", &()).await.unwrap();
    assert!(me.is_none());
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_sessions")
        .fetch_one(&*db)
        .await
        .unwrap();
    assert_eq!(sessions, 0);

    // Login creates a fresh session.
    let logged_in: AuthSession = client
        .call(
            "auth.login",
            &json!({ "email": "ALICE@example.com", "password": "correct-horse" }),
        )
        .await
        .unwrap();
    assert_eq!(logged_in.user.id, session.user.id);
    let who: Option<AuthUser> = client.call("app.whoami", &()).await.unwrap();
    assert_eq!(who, Some(session.user));
}

#[tokio::test]
async fn validation_duplicates_and_bad_credentials() {
    let (_db, _router, client) = setup_with(Auth::new()).await;

    let err = client
        .call::<_, AuthSession>(
            "auth.signup",
            &json!({ "email": "not-an-email", "password": "correct-horse" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);

    let err = client
        .call::<_, AuthSession>(
            "auth.signup",
            &json!({ "email": "a@example.com", "password": "short" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);

    let _: AuthSession = client
        .call(
            "auth.signup",
            &json!({ "email": "a@example.com", "password": "password123" }),
        )
        .await
        .unwrap();

    // Duplicate email (case-insensitive) -> CONFLICT.
    let err = client
        .call::<_, AuthSession>(
            "auth.signup",
            &json!({ "email": "A@EXAMPLE.COM", "password": "password123" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    // Wrong password and unknown email produce the same UNAUTHORIZED message.
    let wrong_pw = client
        .call::<_, AuthSession>(
            "auth.login",
            &json!({ "email": "a@example.com", "password": "wrong-password" }),
        )
        .await
        .unwrap_err();
    let unknown_email = client
        .call::<_, AuthSession>(
            "auth.login",
            &json!({ "email": "nobody@example.com", "password": "wrong-password" }),
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_pw.code, ErrorCode::Unauthorized);
    assert_eq!(unknown_email.code, ErrorCode::Unauthorized);
    assert_eq!(wrong_pw.message, unknown_email.message);
}

#[tokio::test]
async fn allow_signup_false_blocks_signup() {
    let (_db, _router, client) = setup_with(Auth::new().allow_signup(false)).await;
    let err = client
        .call::<_, AuthSession>(
            "auth.signup",
            &json!({ "email": "a@example.com", "password": "password123" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);
}

#[tokio::test]
async fn expired_session_is_rejected() {
    let (db, _router, client) = setup_with(Auth::new()).await;
    let _: AuthSession = client
        .call(
            "auth.signup",
            &json!({ "email": "a@example.com", "password": "password123" }),
        )
        .await
        .unwrap();

    sqlx::query(
        "UPDATE northstack_sessions
         SET expires_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-1 seconds')",
    )
    .execute(&*db)
    .await
    .unwrap();

    let me: Option<AuthSession> = client.call("auth.me", &()).await.unwrap();
    assert!(me.is_none());
    let err = client
        .call::<_, AuthUser>("app.secret", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthorized);
}

#[tokio::test]
async fn csrf_origin_check_and_client_isolation() {
    let (_db, router, alice) =
        setup_with(Auth::new().trusted_origin("https://trusted.example.com")).await;
    let bob = Client::new(router.clone());

    let _: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123" }),
        )
        .await
        .unwrap();
    // Separate Client instance does not share cookies.
    assert!(
        bob.call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );

    // Cross-origin POST /rpc/* is blocked.
    let evil = Client::new(router.clone())
        .with_header("host", "app.example.com")
        .with_header("origin", "https://evil.example.com");
    let err = evil
        .call::<_, Option<AuthSession>>("auth.me", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // Same-origin and explicitly trusted origins are allowed.
    let same_origin = Client::new(router.clone())
        .with_header("host", "app.example.com")
        .with_header("origin", "https://app.example.com");
    assert!(
        same_origin
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .is_ok()
    );
    let trusted = Client::new(router)
        .with_header("host", "app.example.com")
        .with_header("origin", "https://trusted.example.com");
    assert!(
        trusted
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn auth_codegen_and_schema_skip() {
    let db = db(&NONE).await;
    // Framework auth tables are skipped by gen-db.
    let schema = northstack::schema::Schema::load(&db)
        .await
        .unwrap()
        .render()
        .unwrap();
    assert!(!schema.contains("NorthstackUser"), "{schema}");
    assert!(!schema.contains("NorthstackSession"), "{schema}");

    // gen-ts writes typed auth.* procedures and types.
    let dir = std::env::temp_dir().join(format!(
        "northstack-auth-ts-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    App::<()>::new()
        .auth(Auth::new())
        .rpc_ref()
        .generate_ts(&dir)
        .unwrap();
    let api = std::fs::read_to_string(dir.join("api.ts")).unwrap();
    assert!(api.contains("signup: mutation(\"auth.signup\")"), "{api}");
    assert!(api.contains("login: mutation(\"auth.login\")"), "{api}");
    assert!(api.contains("logout: mutation(\"auth.logout\")"), "{api}");
    assert!(api.contains("me: query(\"auth.me\")"), "{api}");
    assert!(dir.join("types/AuthUser.ts").is_file());
    assert!(dir.join("types/AuthSession.ts").is_file());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn orgs_create_switch_and_login_default() {
    let (_db, router, alice) = setup_with(Auth::new().organizations()).await;
    let bob = Client::new(router.clone());

    // Unauthenticated require_org -> UNAUTHORIZED.
    let err = alice
        .call::<_, AuthOrg>("app.activeOrg", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthorized);

    let _: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123", "name": "Alice" }),
        )
        .await
        .unwrap();
    let _: AuthSession = bob
        .call(
            "auth.signup",
            &json!({ "email": "bob@example.com", "password": "password123", "name": "Bob" }),
        )
        .await
        .unwrap();

    // Logged in without an org -> FORBIDDEN.
    let err = alice
        .call::<_, AuthOrg>("app.activeOrg", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // Create first org: becomes active, caller is owner, slug derived.
    let acme: AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Acme Corp" }))
        .await
        .unwrap();
    assert_eq!(acme.slug, "acme-corp");
    assert_eq!(acme.role, OrgRole::Owner);

    let active: AuthOrg = alice.call("app.activeOrg", &()).await.unwrap();
    assert_eq!(active, acme);

    // Another user creating an org with the same name gets a unique suffixed slug.
    let bob_acme: AuthOrg = bob
        .call("orgs.create", &json!({ "name": "Acme Corp" }))
        .await
        .unwrap();
    assert_ne!(bob_acme.slug, acme.slug);
    assert!(bob_acme.slug.starts_with("acme-corp-"));

    // Explicit duplicate slug -> CONFLICT.
    let err = alice
        .call::<_, AuthOrg>(
            "orgs.create",
            &json!({ "name": "Dup", "slug": "acme-corp" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    // Create second org and switch back and forth.
    let beta: AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Beta", "slug": "beta" }))
        .await
        .unwrap();
    assert_eq!(
        alice
            .call::<_, AuthOrg>("app.activeOrg", &())
            .await
            .unwrap(),
        beta
    );
    let all: Vec<AuthOrg> = alice.call("orgs.list", &()).await.unwrap();
    assert_eq!(all, vec![acme.clone(), beta.clone()]);

    let switched: AuthOrg = alice
        .call("orgs.setActive", &json!({ "orgId": acme.id }))
        .await
        .unwrap();
    assert_eq!(switched, acme);
    assert_eq!(
        alice
            .call::<_, AuthOrg>("app.activeOrg", &())
            .await
            .unwrap(),
        acme
    );

    // Non-member cannot switch into Alice's org.
    let err = bob
        .call::<_, AuthOrg>("orgs.setActive", &json!({ "orgId": acme.id }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // Logout and login again: first org is selected automatically.
    let (): () = alice.call("auth.logout", &()).await.unwrap();
    let logged_in: AuthSession = alice
        .call(
            "auth.login",
            &json!({ "email": "alice@example.com", "password": "password123" }),
        )
        .await
        .unwrap();
    assert_eq!(logged_in.org, Some(acme));
}

#[tokio::test]
async fn orgs_invites_roles_last_owner_and_live_revocation() {
    let (db, router, alice) = setup_with(Auth::new().organizations()).await;
    let bob = Client::new(router.clone());
    let carol = Client::new(router);

    let alice_s: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123", "name": "Alice" }),
        )
        .await
        .unwrap();
    let bob_s: AuthSession = bob
        .call(
            "auth.signup",
            &json!({ "email": "bob@example.com", "password": "password123", "name": "Bob" }),
        )
        .await
        .unwrap();
    let _: AuthSession = carol
        .call(
            "auth.signup",
            &json!({ "email": "carol@example.com", "password": "password123", "name": "Carol" }),
        )
        .await
        .unwrap();

    let acme: AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Acme" }))
        .await
        .unwrap();

    // Invite Bob as a member.
    let invite: OrgInvite = alice
        .call("orgs.invite", &json!({ "email": "BOB@example.com" }))
        .await
        .unwrap();
    assert_eq!(invite.email, "bob@example.com");
    assert_eq!(invite.role, OrgRole::Member);

    // Carol cannot accept Bob's invite.
    let err = carol
        .call::<_, AuthOrg>("orgs.acceptInvite", &json!({ "token": invite.token }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // Bob accepts the invite: joins as member and it becomes his active org.
    let joined: AuthOrg = bob
        .call("orgs.acceptInvite", &json!({ "token": invite.token }))
        .await
        .unwrap();
    assert_eq!(joined.id, acme.id);
    assert_eq!(joined.role, OrgRole::Member);

    // Token is single-use.
    let err = bob
        .call::<_, AuthOrg>("orgs.acceptInvite", &json!({ "token": invite.token }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Re-inviting an existing member -> CONFLICT.
    let err = alice
        .call::<_, OrgInvite>("orgs.invite", &json!({ "email": "bob@example.com" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    // Expired invite -> NOT_FOUND.
    let expired: OrgInvite = alice
        .call("orgs.invite", &json!({ "email": "carol@example.com" }))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE northstack_org_invites
         SET expires_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-1 seconds')",
    )
    .execute(&*db)
    .await
    .unwrap();
    let err = carol
        .call::<_, AuthOrg>("orgs.acceptInvite", &json!({ "token": expired.token }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Member cannot call Admin-only procedures.
    let err = bob
        .call::<_, AuthOrg>("app.adminOnly", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    // Last owner cannot demote or remove themselves.
    let err = alice
        .call::<_, ()>(
            "orgs.updateRole",
            &json!({ "userId": alice_s.user.id, "role": "admin" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
    let err = alice
        .call::<_, ()>("orgs.removeMember", &json!({ "userId": alice_s.user.id }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);

    // Owner promotes Bob to admin: Bob immediately passes adminOnly on the next request.
    let (): () = alice
        .call(
            "orgs.updateRole",
            &json!({ "userId": bob_s.user.id, "role": "admin" }),
        )
        .await
        .unwrap();
    let as_admin: AuthOrg = bob.call("app.adminOnly", &()).await.unwrap();
    assert_eq!(as_admin.role, OrgRole::Admin);

    // Admin cannot demote or remove an owner, or promote to owner.
    let err = bob
        .call::<_, ()>(
            "orgs.updateRole",
            &json!({ "userId": alice_s.user.id, "role": "member" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);
    let err = bob
        .call::<_, ()>(
            "orgs.updateRole",
            &json!({ "userId": bob_s.user.id, "role": "owner" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);

    let members: Vec<OrgMember> = alice.call("orgs.members", &()).await.unwrap();
    assert_eq!(members.len(), 2);

    // Removing Bob revokes his active org immediately on his next request.
    let (): () = alice
        .call("orgs.removeMember", &json!({ "userId": bob_s.user.id }))
        .await
        .unwrap();
    let err = bob
        .call::<_, AuthOrg>("app.activeOrg", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);
    let bob_me: Option<AuthSession> = bob.call("auth.me", &()).await.unwrap();
    assert_eq!(bob_me.unwrap().org, None);
}

#[tokio::test]
async fn orgs_codegen_and_schema_skip() {
    let db = db(&NONE).await;
    let schema = northstack::schema::Schema::load(&db)
        .await
        .unwrap()
        .render()
        .unwrap();
    assert!(!schema.contains("NorthstackOrg"), "{schema}");

    let dir = std::env::temp_dir().join(format!(
        "northstack-orgs-ts-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    App::<()>::new()
        .auth(Auth::new().organizations())
        .rpc_ref()
        .generate_ts(&dir)
        .unwrap();
    let api = std::fs::read_to_string(dir.join("api.ts")).unwrap();
    for proc_ in [
        "orgs.list",
        "orgs.create",
        "orgs.setActive",
        "orgs.members",
        "orgs.updateRole",
        "orgs.removeMember",
        "orgs.invite",
        "orgs.acceptInvite",
    ] {
        assert!(api.contains(proc_), "missing {proc_} in:\n{api}");
    }
    assert!(dir.join("types/AuthOrg.ts").is_file());
    assert!(dir.join("types/OrgRole.ts").is_file());
    assert!(dir.join("types/OrgMember.ts").is_file());
    assert!(dir.join("types/OrgInvite.ts").is_file());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn password_reset_and_change_password() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let app = App::<()>::new()
        .mailer(northstack::Mailer::capture("auth@example.com"))
        .auth(Auth::new().app_url("https://app.example.com"));
    let router = app.router((), pool.clone(), Duration::from_secs(30));
    let session_a = Client::new(router.clone());
    let session_b = Client::new(router.clone());

    let _: AuthSession = session_a
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "old-password" }),
        )
        .await
        .unwrap();
    let _: AuthSession = session_b
        .call(
            "auth.login",
            &json!({ "email": "alice@example.com", "password": "old-password" }),
        )
        .await
        .unwrap();

    // Unknown email succeeds silently without enqueueing an email.
    let (): () = session_a
        .call(
            "auth.requestPasswordReset",
            &json!({ "email": "nobody@example.com" }),
        )
        .await
        .unwrap();
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 0);

    // Known email enqueues a reset email with a token link.
    let (): () = session_a
        .call(
            "auth.requestPasswordReset",
            &json!({ "email": "alice@example.com" }),
        )
        .await
        .unwrap();
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 1);
    let sent = northstack::mail::sent(&pool).await.unwrap();
    assert_eq!(sent.len(), 1);
    let token = sent[0]
        .text_body
        .split("?token=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    // Resetting password logs in the caller and revokes all older sessions.
    let resetter = Client::new(router.clone());
    let session: AuthSession = resetter
        .call(
            "auth.resetPassword",
            &json!({ "token": token, "password": "new-password-1" }),
        )
        .await
        .unwrap();
    assert_eq!(session.user.email, "alice@example.com");

    // Token is single-use.
    let err = resetter
        .call::<_, AuthSession>(
            "auth.resetPassword",
            &json!({ "token": token, "password": "another-password" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Earlier sessions were revoked.
    assert!(
        session_a
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        session_b
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );

    // Old password rejected, new password works, then changePassword works and revokes other sessions.
    let err = session_a
        .call::<_, AuthSession>(
            "auth.login",
            &json!({ "email": "alice@example.com", "password": "old-password" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthorized);
    let _: AuthSession = session_a
        .call(
            "auth.login",
            &json!({ "email": "alice@example.com", "password": "new-password-1" }),
        )
        .await
        .unwrap();

    let (): () = resetter
        .call(
            "auth.changePassword",
            &json!({ "currentPassword": "new-password-1", "newPassword": "newer-password-2" }),
        )
        .await
        .unwrap();
    // resetter stays logged in; session_a was revoked.
    assert!(
        resetter
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        session_a
            .call::<_, Option<AuthSession>>("auth.me", &())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn oauth_google_and_github_end_to_end() {
    use axum::Json;
    use axum::routing::{get, post};

    // Mock OAuth server covering both Google (userinfo email) and GitHub (/user/emails).
    let mock = axum::Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({ "access_token": "tok_123", "token_type": "Bearer" })) }),
        )
        .route(
            "/google/userinfo",
            get(|| async {
                Json(json!({
                    "sub": "google-user-42",
                    "email": "OAuth@Example.com",
                    "email_verified": true,
                    "name": "OAuth User"
                }))
            }),
        )
        .route(
            "/github/user",
            get(|| async { Json(json!({ "id": 999, "login": "octocat", "name": "Octo Cat" })) }),
        )
        .route(
            "/github/emails",
            get(|| async {
                Json(json!([
                    { "email": "unverified@example.com", "primary": false, "verified": false },
                    { "email": "oauth@example.com", "primary": true, "verified": true }
                ]))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });
    let base = format!("http://{addr}");

    let google = northstack::OAuthProvider {
        name: "google".into(),
        client_id: "cid".into(),
        client_secret: "csec".into(),
        auth_url: format!("{base}/google/auth"),
        token_url: format!("{base}/token"),
        userinfo_url: format!("{base}/google/userinfo"),
        emails_url: None,
        scopes: "openid email profile".into(),
    };
    let github = northstack::OAuthProvider {
        name: "github".into(),
        client_id: "gid".into(),
        client_secret: "gsec".into(),
        auth_url: format!("{base}/github/auth"),
        token_url: format!("{base}/token"),
        userinfo_url: format!("{base}/github/user"),
        emails_url: Some(format!("{base}/github/emails")),
        scopes: "read:user user:email".into(),
    };

    let db = db(&NONE).await;
    let app = App::<()>::new().auth(
        Auth::new()
            .app_url("http://localhost:3000")
            .oauth_provider(google)
            .oauth_provider(github),
    );
    let router = app.router((), db.pool(), Duration::from_secs(30));
    let client = Client::new(router.clone());

    let providers: Vec<String> = client.call("auth.providers", &()).await.unwrap();
    assert_eq!(providers, vec!["github", "google"]);

    // 1. Start Google OAuth with a next path.
    let (status, headers, _) = client
        .get_response("/auth/oauth/google?next=/dashboard")
        .await;
    assert_eq!(status, 302);
    let loc = headers.get("location").unwrap().to_str().unwrap();
    assert!(loc.starts_with(&format!("{base}/google/auth?")));
    let state = loc.split("state=").nth(1).unwrap().to_string();

    // Tampered state is rejected.
    let (bad_status, _) = client
        .get("/auth/oauth/google/callback?code=abc&state=wrong")
        .await;
    assert_eq!(bad_status, 403);

    // Valid callback creates user, links account, sets session cookie, and redirects to /dashboard.
    let (cb_status, cb_headers, _) = client
        .get_response(&format!(
            "/auth/oauth/google/callback?code=abc&state={state}"
        ))
        .await;
    assert_eq!(cb_status, 302);
    assert_eq!(
        cb_headers.get("location").unwrap().to_str().unwrap(),
        "/dashboard"
    );

    let me: AuthSession = client
        .call::<_, Option<AuthSession>>("auth.me", &())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(me.user.email, "oauth@example.com");
    assert_eq!(me.user.name, "OAuth User");

    // Replaying the same OAuth state is rejected (single-use).
    let (replay_status, _) = client
        .get(&format!(
            "/auth/oauth/google/callback?code=abc&state={state}"
        ))
        .await;
    assert_eq!(replay_status, 403);

    // 2. GitHub OAuth with the same verified email links to the existing user.
    let gh_client = Client::new(router);
    let (s2, h2, _) = gh_client
        .get_response("/auth/oauth/github?next=//evil.com")
        .await;
    assert_eq!(s2, 302);
    let gh_state = h2
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .split("state=")
        .nth(1)
        .unwrap()
        .to_string();
    let (cb2, cb2_h, _) = gh_client
        .get_response(&format!(
            "/auth/oauth/github/callback?code=xyz&state={gh_state}"
        ))
        .await;
    assert_eq!(cb2, 302);
    // Open redirect "//evil.com" was sanitized back to "/".
    assert_eq!(cb2_h.get("location").unwrap().to_str().unwrap(), "/");

    let gh_me: AuthSession = gh_client
        .call::<_, Option<AuthSession>>("auth.me", &())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        gh_me.user.id, me.user.id,
        "verified email auto-links GitHub to the existing user"
    );

    server.abort();
}
