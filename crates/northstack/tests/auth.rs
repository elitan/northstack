//! End-to-end tests for built-in authentication through the real HTTP router.

use std::time::Duration;

use northstack::testing::{Client, TestDb, db};
use northstack::{App, Auth, AuthSession, AuthUser, Ctx, ErrorCode, Rpc, RpcResult};
use serde_json::json;
use sqlx::migrate::Migrator;

static NONE: Migrator = Migrator::DEFAULT;

async fn secret(ctx: Ctx<()>, _input: ()) -> RpcResult<AuthUser> {
    ctx.require_user()
}

async fn whoami(ctx: Ctx<()>, _input: ()) -> RpcResult<Option<AuthUser>> {
    Ok(ctx.user())
}

async fn setup_with(auth: Auth) -> (TestDb, axum::Router, Client) {
    let db = db(&NONE).await;
    let app = App::new().auth(auth).rpc(
        Rpc::new()
            .query("app.secret", secret)
            .query("app.whoami", whoami),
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
