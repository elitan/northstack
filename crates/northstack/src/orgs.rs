//! Built-in organizations / workspaces, enabled via
//! [`Auth::organizations`](crate::Auth::organizations).
//!
//! Each session tracks an `active_org_id` verified against live membership on
//! every request. Procedures read the active workspace with `ctx.org()` or
//! `ctx.require_org()?`, and check permissions with `org.require_role(...)`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteExecutor, SqlitePool};
use ts_rs::TS;
use uuid::Uuid;

use crate::auth::{auth_ctx, normalize_email, random_token, sha256};
use crate::error::RpcError;
use crate::rpc::{Ctx, Rpc};
use crate::{RpcResult, ensure};

const MAX_ORG_NAME_LEN: usize = 100;
const MIN_SLUG_LEN: usize = 2;
const MAX_SLUG_LEN: usize = 64;

/// A member's role within an organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, TS)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum OrgRole {
    Owner,
    Admin,
    Member,
}

impl OrgRole {
    /// True if `self` has at least the permissions of `required`
    /// (`Owner` > `Admin` > `Member`).
    pub fn satisfies(self, required: OrgRole) -> bool {
        self.rank() >= required.rank()
    }

    fn rank(self) -> u8 {
        match self {
            OrgRole::Member => 1,
            OrgRole::Admin => 2,
            OrgRole::Owner => 3,
        }
    }
}

/// An organization and the current user's role in it. Returned by
/// [`Ctx::org`], [`Ctx::require_org`], `orgs.list`, `orgs.create`,
/// `orgs.setActive`, and `orgs.acceptInvite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuthOrg {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub role: OrgRole,
}

impl AuthOrg {
    /// Return `FORBIDDEN` unless the caller's role satisfies `required`.
    pub fn require_role(&self, required: OrgRole) -> RpcResult<()> {
        if self.role.satisfies(required) {
            Ok(())
        } else {
            Err(RpcError::forbidden("insufficient organization role"))
        }
    }
}

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for AuthOrg {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Self> {
        use sqlx::Row;
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            slug: row.try_get("slug")?,
            role: row.try_get("role")?,
        })
    }
}

/// A member row returned by `orgs.members`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct OrgMember {
    pub user_id: Uuid,
    pub email: String,
    pub name: String,
    pub role: OrgRole,
    pub joined_at: DateTime<Utc>,
}

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for OrgMember {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Self> {
        use sqlx::Row;
        Ok(Self {
            user_id: row.try_get("user_id")?,
            email: row.try_get("email")?,
            name: row.try_get("name")?,
            role: row.try_get("role")?,
            joined_at: row.try_get("joined_at")?,
        })
    }
}

/// Input to `orgs.create`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateOrgInput {
    pub name: String,
    /// Optional URL-safe slug (`[a-z0-9-]`). Derived from `name` if omitted.
    #[serde(default)]
    #[ts(optional)]
    pub slug: Option<String>,
}

/// Input to `orgs.setActive`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetActiveOrgInput {
    pub org_id: Uuid,
}

/// Input to `orgs.updateRole`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMemberRoleInput {
    pub user_id: Uuid,
    pub role: OrgRole,
}

/// Input to `orgs.removeMember`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RemoveMemberInput {
    pub user_id: Uuid,
}

/// Input to `orgs.invite`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct InviteMemberInput {
    pub email: String,
    /// Defaults to `member`.
    #[serde(default)]
    #[ts(optional)]
    pub role: Option<OrgRole>,
}

/// Returned by `orgs.invite`. Pass `token` to the invitee (e.g. via email link)
/// so they can call `orgs.acceptInvite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct OrgInvite {
    pub token: String,
    pub email: String,
    pub role: OrgRole,
    pub expires_at: DateTime<Utc>,
}

/// Input to `orgs.acceptInvite`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AcceptInviteInput {
    pub token: String,
}

/// Register the built-in `orgs.*` procedures.
pub(crate) fn rpc<S: Clone + Send + Sync + 'static>() -> Rpc<S> {
    Rpc::new()
        .query("orgs.list", list::<S>)
        .mutation("orgs.create", create::<S>)
        .mutation("orgs.setActive", set_active::<S>)
        .query("orgs.members", members::<S>)
        .mutation("orgs.updateRole", update_role::<S>)
        .mutation("orgs.removeMember", remove_member::<S>)
        .mutation("orgs.invite", invite::<S>)
        .mutation("orgs.acceptInvite", accept_invite::<S>)
}

/// The `+` keeps SQLite off the `active_org_id` index: it would read the
/// sessions of the whole organization instead of the user's few.
const LEAVE_ACTIVE_ORG: &str = "UPDATE northstack_sessions SET active_org_id = NULL
     WHERE user_id = $1 AND +active_org_id = $2";

/// Clear `org_id` from the sessions of a user who is no longer a member.
pub(crate) async fn leave_active_org(
    db: impl SqliteExecutor<'_>,
    user_id: Uuid,
    org_id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query(LEAVE_ACTIVE_ORG)
        .bind(user_id)
        .bind(org_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The user's first organization (oldest membership), used to populate
/// `active_org_id` on login when organizations are enabled.
pub(crate) async fn first_org_for_user(
    pool: &SqlitePool,
    user_id: Uuid,
) -> sqlx::Result<Option<AuthOrg>> {
    sqlx::query_as(
        "SELECT o.id, o.name, o.slug, m.role
         FROM northstack_org_members m
         JOIN northstack_orgs o ON o.id = m.org_id
         WHERE m.user_id = $1
         ORDER BY m.created_at ASC, o.id ASC
         LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

async fn list<S>(ctx: Ctx<S>, _input: ()) -> RpcResult<Vec<AuthOrg>> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let orgs: Vec<AuthOrg> = sqlx::query_as(
        "SELECT o.id, o.name, o.slug, m.role
         FROM northstack_org_members m
         JOIN northstack_orgs o ON o.id = m.org_id
         WHERE m.user_id = $1
         ORDER BY m.created_at ASC, o.id ASC",
    )
    .bind(user.id)
    .fetch_all(&ac.pool)
    .await?;
    Ok(orgs)
}

async fn create<S>(ctx: Ctx<S>, input: CreateOrgInput) -> RpcResult<AuthOrg> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let name = validate_org_name(&input.name)?;
    let explicit_slug = input.slug.is_some();
    let slug = match input.slug.as_deref() {
        Some(s) => validate_slug(s)?,
        None => derive_slug(name),
    };

    let mut tx = crate::db::begin(&ac.pool).await?;
    let id = Uuid::now_v7();
    let final_slug = match insert_org(&mut *tx, id, name, &slug).await {
        Ok(()) => slug,
        Err(sqlx::Error::Database(db)) if db.is_unique_violation() && !explicit_slug => {
            let suffixed = with_random_suffix(&slug);
            insert_org(&mut *tx, id, name, &suffixed)
                .await
                .map_err(map_slug_conflict)?;
            suffixed
        }
        Err(e) => return Err(map_slug_conflict(e)),
    };

    sqlx::query(
        "INSERT INTO northstack_org_members (org_id, user_id, role)
         VALUES ($1, $2, 'owner')",
    )
    .bind(id)
    .bind(user.id)
    .execute(&mut *tx)
    .await?;

    if let Some(hash) = &ac.session_token_hash {
        set_session_org(&mut *tx, hash, id).await?;
    }
    tx.commit().await?;

    Ok(AuthOrg {
        id,
        name: name.to_string(),
        slug: final_slug,
        role: OrgRole::Owner,
    })
}

async fn set_active<S>(ctx: Ctx<S>, input: SetActiveOrgInput) -> RpcResult<AuthOrg> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let org: AuthOrg = sqlx::query_as(
        "SELECT o.id, o.name, o.slug, m.role
         FROM northstack_org_members m
         JOIN northstack_orgs o ON o.id = m.org_id
         WHERE m.org_id = $1 AND m.user_id = $2",
    )
    .bind(input.org_id)
    .bind(user.id)
    .fetch_optional(&ac.pool)
    .await?
    .ok_or_else(|| RpcError::forbidden("not a member of this organization"))?;

    if let Some(hash) = &ac.session_token_hash {
        set_session_org(&ac.pool, hash, org.id).await?;
    }
    Ok(org)
}

async fn members<S>(ctx: Ctx<S>, _input: ()) -> RpcResult<Vec<OrgMember>> {
    let ac = auth_ctx(&ctx)?;
    let org = ctx.require_org()?;
    let rows: Vec<OrgMember> = sqlx::query_as(
        "SELECT u.id AS user_id, u.email, u.name, m.role, m.created_at AS joined_at
         FROM northstack_org_members m
         JOIN northstack_users u ON u.id = m.user_id
         WHERE m.org_id = $1
         ORDER BY m.created_at ASC, u.id ASC",
    )
    .bind(org.id)
    .fetch_all(&ac.pool)
    .await?;
    Ok(rows)
}

async fn update_role<S>(ctx: Ctx<S>, input: UpdateMemberRoleInput) -> RpcResult<()> {
    let ac = auth_ctx(&ctx)?;
    let org = ctx.require_org()?;
    org.require_role(OrgRole::Admin)?;
    if input.role == OrgRole::Owner {
        org.require_role(OrgRole::Owner)?;
    }

    let mut tx = crate::db::begin(&ac.pool).await?;
    let current: OrgRole = sqlx::query_scalar(
        "SELECT role FROM northstack_org_members WHERE org_id = $1 AND user_id = $2",
    )
    .bind(org.id)
    .bind(input.user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| RpcError::not_found("member not found"))?;

    if current == OrgRole::Owner {
        org.require_role(OrgRole::Owner)?;
        if input.role != OrgRole::Owner && owner_count(&mut *tx, org.id).await? <= 1 {
            return Err(RpcError::bad_request("cannot demote the last owner"));
        }
    }

    sqlx::query("UPDATE northstack_org_members SET role = $3 WHERE org_id = $1 AND user_id = $2")
        .bind(org.id)
        .bind(input.user_id)
        .bind(input.role)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn remove_member<S>(ctx: Ctx<S>, input: RemoveMemberInput) -> RpcResult<()> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let org = ctx.require_org()?;
    let self_leave = input.user_id == user.id;
    if !self_leave {
        org.require_role(OrgRole::Admin)?;
    }

    let mut tx = crate::db::begin(&ac.pool).await?;
    let target_role: OrgRole = sqlx::query_scalar(
        "SELECT role FROM northstack_org_members WHERE org_id = $1 AND user_id = $2",
    )
    .bind(org.id)
    .bind(input.user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| RpcError::not_found("member not found"))?;

    if !self_leave && target_role.satisfies(OrgRole::Admin) {
        org.require_role(OrgRole::Owner)?;
    }
    if target_role == OrgRole::Owner && owner_count(&mut *tx, org.id).await? <= 1 {
        return Err(RpcError::bad_request("cannot remove the last owner"));
    }

    sqlx::query("DELETE FROM northstack_org_members WHERE org_id = $1 AND user_id = $2")
        .bind(org.id)
        .bind(input.user_id)
        .execute(&mut *tx)
        .await?;
    leave_active_org(&mut *tx, input.user_id, org.id).await?;
    tx.commit().await?;
    Ok(())
}

async fn invite<S>(ctx: Ctx<S>, input: InviteMemberInput) -> RpcResult<OrgInvite> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let org = ctx.require_org()?;
    org.require_role(OrgRole::Admin)?;
    let role = input.role.unwrap_or(OrgRole::Member);
    if role == OrgRole::Owner {
        org.require_role(OrgRole::Owner)?;
    }
    let email = normalize_email(&input.email)?;

    let already_member: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM northstack_org_members m
             JOIN northstack_users u ON u.id = m.user_id
             WHERE m.org_id = $1 AND u.email = $2
         )",
    )
    .bind(org.id)
    .bind(&email)
    .fetch_one(&ac.pool)
    .await?;
    if already_member {
        return Err(RpcError::conflict(
            "user is already a member of this organization",
        ));
    }

    let token = random_token();
    let hash = sha256(token.as_bytes());
    let expires_at = Utc::now()
        + chrono::Duration::from_std(ac.config.invite_ttl_duration())
            .unwrap_or_else(|_| chrono::Duration::days(7));

    let base = ac.config.app_base_url(&ctx.parts.headers);
    let link = format!("{base}/accept-invite?token={token}");

    let mut tx = crate::db::begin(&ac.pool).await?;
    sqlx::query(
        "INSERT INTO northstack_org_invites (token_hash, org_id, email, role, invited_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&hash)
    .bind(org.id)
    .bind(&email)
    .bind(role)
    .bind(user.id)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    crate::mail::enqueue(
        &mut *tx,
        crate::mail::Email::new(
            &email,
            format!("You're invited to join {}", org.name),
            format!(
                "You've been invited to join {} as {}.\n\nAccept your invitation:\n{link}\n",
                org.name,
                match role {
                    OrgRole::Owner => "owner",
                    OrgRole::Admin => "admin",
                    OrgRole::Member => "member",
                }
            ),
        ),
    )
    .await?;
    tx.commit().await?;

    Ok(OrgInvite {
        token,
        email,
        role,
        expires_at,
    })
}

async fn accept_invite<S>(ctx: Ctx<S>, input: AcceptInviteInput) -> RpcResult<AuthOrg> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    let token = input.token.trim();
    ensure!(!token.is_empty(), "invite token must not be empty");
    let hash = sha256(token.as_bytes());

    let mut tx = crate::db::begin(&ac.pool).await?;
    let row: Option<(Uuid, String, OrgRole)> = sqlx::query_as(
        "SELECT org_id, email, role
         FROM northstack_org_invites
         WHERE token_hash = $1
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((org_id, email, role)) = row else {
        return Err(RpcError::not_found("invite not found or expired"));
    };
    if email != user.email {
        return Err(RpcError::forbidden(
            "this invite was sent to a different email address",
        ));
    }

    sqlx::query(
        "INSERT INTO northstack_org_members (org_id, user_id, role)
         VALUES ($1, $2, $3)
         ON CONFLICT (org_id, user_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(user.id)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM northstack_org_invites WHERE token_hash = $1")
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
    if let Some(session_hash) = &ac.session_token_hash {
        set_session_org(&mut *tx, session_hash, org_id).await?;
    }
    let org: AuthOrg = sqlx::query_as(
        "SELECT o.id, o.name, o.slug, m.role
         FROM northstack_org_members m
         JOIN northstack_orgs o ON o.id = m.org_id
         WHERE m.org_id = $1 AND m.user_id = $2",
    )
    .bind(org_id)
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(org)
}

// --- helpers -----------------------------------------------------------------

async fn insert_org<'e>(
    db: impl SqliteExecutor<'e>,
    id: Uuid,
    name: &str,
    slug: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO northstack_orgs (id, name, slug) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(name)
        .bind(slug)
        .execute(db)
        .await
        .map(|_| ())
}

fn map_slug_conflict(err: sqlx::Error) -> RpcError {
    match &err {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            RpcError::conflict("an organization with this slug already exists")
        }
        _ => RpcError::from(err),
    }
}

async fn set_session_org<'e>(
    db: impl SqliteExecutor<'e>,
    token_hash: &[u8],
    org_id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE northstack_sessions SET active_org_id = $2 WHERE token_hash = $1")
        .bind(token_hash)
        .bind(org_id)
        .execute(db)
        .await
        .map(|_| ())
}

async fn owner_count<'e>(db: impl SqliteExecutor<'e>, org_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM northstack_org_members WHERE org_id = $1 AND role = 'owner'",
    )
    .bind(org_id)
    .fetch_one(db)
    .await
}

fn validate_org_name(name: &str) -> RpcResult<&str> {
    let name = name.trim();
    ensure!(!name.is_empty(), "organization name must not be empty");
    ensure!(
        name.chars().count() <= MAX_ORG_NAME_LEN,
        "organization name must be at most {MAX_ORG_NAME_LEN} characters"
    );
    Ok(name)
}

fn validate_slug(raw: &str) -> RpcResult<String> {
    let slug = raw.trim().to_ascii_lowercase();
    ensure!(
        (MIN_SLUG_LEN..=MAX_SLUG_LEN).contains(&slug.len()),
        "slug must be between {MIN_SLUG_LEN} and {MAX_SLUG_LEN} characters"
    );
    let valid = !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ensure!(
        valid,
        "slug must use lowercase letters, numbers, and single hyphens"
    );
    Ok(slug)
}

fn derive_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > MAX_SLUG_LEN {
        slug.truncate(MAX_SLUG_LEN);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.len() < MIN_SLUG_LEN {
        let suffix = &random_token()[..6];
        if slug.is_empty() {
            format!("org-{suffix}")
        } else {
            format!("{slug}-{suffix}")
        }
    } else {
        slug
    }
}

fn with_random_suffix(slug: &str) -> String {
    let suffix = &random_token()[..6];
    let max_prefix = MAX_SLUG_LEN - suffix.len() - 1;
    let prefix = slug.get(..max_prefix).unwrap_or(slug).trim_end_matches('-');
    format!("{prefix}-{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_validation_and_derivation() {
        assert_eq!(derive_slug("Acme Corp!"), "acme-corp");
        assert_eq!(derive_slug("  My   Team 42 "), "my-team-42");
        assert!(derive_slug("!!!").starts_with("org-"));
        assert_eq!(validate_slug("acme-corp").unwrap(), "acme-corp");
        assert!(validate_slug("-bad").is_err());
        assert!(validate_slug("bad--slug").is_err());
        assert!(validate_slug("a").is_err());
    }

    #[test]
    fn role_hierarchy() {
        assert!(OrgRole::Owner.satisfies(OrgRole::Owner));
        assert!(OrgRole::Owner.satisfies(OrgRole::Admin));
        assert!(OrgRole::Owner.satisfies(OrgRole::Member));
        assert!(!OrgRole::Admin.satisfies(OrgRole::Owner));
        assert!(OrgRole::Admin.satisfies(OrgRole::Admin));
        assert!(OrgRole::Admin.satisfies(OrgRole::Member));
        assert!(!OrgRole::Member.satisfies(OrgRole::Admin));
        assert!(OrgRole::Member.satisfies(OrgRole::Member));
    }

    /// Removing one member of a huge organization reads that user's sessions,
    /// not the organization's.
    #[tokio::test]
    async fn leaving_an_org_looks_up_sessions_by_user() {
        let db = crate::testing::db(&sqlx::migrate::Migrator::DEFAULT).await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LEAVE_ACTIVE_ORG}"
        )))
        .bind(Uuid::nil())
        .bind(Uuid::nil())
        .fetch_all(&*db)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|step| step
                .3
                .contains("USING INDEX northstack_sessions_user (user_id=?)")),
            "{plan:?}"
        );
    }
}
