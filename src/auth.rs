use std::{
    net::{IpAddr, SocketAddr},
    sync::LazyLock,
};

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core::OsRng},
};
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::{
    AppState,
    audit::{self, NewAuditEvent},
    error::{ApiError, ApiResult},
};

const SESSION_COOKIE: &str = "carobaguard_session";

static DUMMY_ARGON2_HASH: LazyLock<String> = LazyLock::new(|| {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(b"carobaguard-dummy-password-timing-guard", &salt)
        .map(|hash| hash.to_string())
        .unwrap_or_else(|_| {
            "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQxMjM0NTY3OA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned()
        })
});

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Operator,
    Viewer,
    AiAgent,
}

impl Role {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "operator" => Some(Self::Operator),
            "viewer" => Some(Self::Viewer),
            "ai_agent" => Some(Self::AiAgent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Viewer => "viewer",
            Self::AiAgent => "ai_agent",
        }
    }

    pub fn require(self, required: Role) -> ApiResult<()> {
        let level = |role| match role {
            Role::Viewer => 0,
            Role::Operator => 1,
            Role::Admin => 2,
            Role::AiAgent => 0,
        };
        if self == Role::AiAgent || level(self) < level(required) {
            return Err(ApiError::forbidden(
                "this role cannot perform the operation",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AuthUser {
    pub id: String,
    pub username: String,
    pub role: Role,
    #[serde(skip)]
    pub session_id: String,
    #[serde(skip)]
    pub csrf_token: String,
    #[serde(skip)]
    pub expires_at: i64,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        authenticate(&state.db, &parts.headers).await
    }
}

#[derive(Deserialize)]
pub struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Serialize)]
pub struct SessionResponse {
    user: AuthUser,
    csrf_token: String,
    expires_at: i64,
}

#[derive(Deserialize)]
pub struct ChangePasswordRequest {
    current_password: String,
    new_password: String,
}

#[derive(Debug, FromRow, Serialize)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub role: String,
    pub enabled: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Deserialize)]
pub struct CreateUserRequest {
    username: String,
    password: String,
    role: Role,
}

#[derive(Deserialize)]
pub struct UpdateUserRequest {
    role: Option<Role>,
    enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct SessionsQuery {
    all: Option<bool>,
}

#[derive(Debug, FromRow)]
struct SessionRow {
    id: String,
    user_id: String,
    username: String,
    source_ip: Option<String>,
    user_agent: Option<String>,
    created_at: i64,
    expires_at: i64,
    last_seen_at: i64,
}

#[derive(Serialize)]
pub struct ActiveSessionInfo {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub source_ip: Option<String>,
    pub user_agent: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub last_seen_at: i64,
    pub current: bool,
}

pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<LoginRequest>,
) -> ApiResult<Response> {
    if request.username.len() > 128 || request.password.len() > 4096 {
        return Err(ApiError::bad_request("invalid credentials"));
    }
    let username_trimmed = request.username.trim();
    if username_trimmed.is_empty() {
        return Err(ApiError::bad_request("invalid credentials"));
    }
    let source_ip = resolve_client_ip(address, &headers, &state.config.trusted_proxies);
    enforce_login_rate_limit(&state.db, &source_ip, username_trimmed).await?;

    let row: Option<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT id, username, password_hash, role, enabled FROM users WHERE username = ?",
    )
    .bind(username_trimmed)
    .fetch_optional(&state.db)
    .await?;

    let valid = if let Some((_, _, hash, _, enabled)) = &row {
        *enabled == 1 && verify_password(request.password.clone(), hash.clone()).await
    } else {
        let _ = verify_password(request.password.clone(), DUMMY_ARGON2_HASH.clone()).await;
        false
    };

    record_login_attempt(&state.db, &source_ip, username_trimmed, valid).await?;
    if !valid {
        return Err(ApiError::unauthorized("invalid username or password"));
    }

    let (user_id, username, _, role, _) = row.expect("validated user row must exist");
    let role = Role::parse(&role).ok_or_else(|| ApiError::internal("invalid stored role"))?;
    let token = random_token(32);
    let csrf_token = random_token(24);
    let session_id = Uuid::new_v4().to_string();
    let now = Utc::now().timestamp();
    let expires_at = now + state.config.session_ttl_seconds;
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(512)
        .collect::<String>();
    sqlx::query(
        "INSERT INTO sessions(id, user_id, token_hash, csrf_token, source_ip, user_agent, \
         created_at, expires_at, last_seen_at) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&session_id)
    .bind(&user_id)
    .bind(token_hash(&token))
    .bind(&csrf_token)
    .bind(&source_ip)
    .bind(user_agent)
    .bind(now)
    .bind(expires_at)
    .bind(now)
    .execute(&state.db)
    .await?;

    let user = AuthUser {
        id: user_id,
        username,
        role,
        session_id,
        csrf_token: csrf_token.clone(),
        expires_at,
    };
    let body = Json(SessionResponse {
        user,
        csrf_token,
        expires_at,
    });
    let mut response = body.into_response();
    let cookie = session_cookie(
        &token,
        state.config.session_ttl_seconds,
        state.config.cookie_secure,
    );
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(ApiError::internal)?,
    );
    Ok(response)
}

pub async fn me(user: AuthUser) -> Json<SessionResponse> {
    Json(SessionResponse {
        csrf_token: user.csrf_token.clone(),
        expires_at: user.expires_at,
        user,
    })
}

pub async fn logout(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
) -> ApiResult<Response> {
    verify_csrf(&user, &headers)?;
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(&user.session_id)
        .execute(&state.db)
        .await?;
    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    let secure = if state.config.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}"
        ))
        .map_err(ApiError::internal)?,
    );
    Ok(response)
}

pub async fn change_password(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(request): Json<ChangePasswordRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    user.role.require(Role::Viewer)?;
    verify_csrf(&user, &headers)?;
    if request.new_password.len() < 12 || request.new_password.len() > 4096 {
        return Err(ApiError::bad_request(
            "new password must have between 12 and 4096 characters",
        ));
    }
    let current_hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
        .bind(&user.id)
        .fetch_one(&state.db)
        .await?;
    if !verify_password(request.current_password, current_hash).await {
        return Err(ApiError::unauthorized("current password is incorrect"));
    }
    let new_hash = hash_password(request.new_password)
        .await
        .map_err(ApiError::internal)?;
    let now = Utc::now().timestamp();
    sqlx::query("UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ?")
        .bind(new_hash)
        .bind(now)
        .bind(&user.id)
        .execute(&state.db)
        .await?;
    let revoked = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND id != ?")
        .bind(&user.id)
        .bind(&user.session_id)
        .execute(&state.db)
        .await?
        .rows_affected();
    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "auth.password.change",
            target: &user.id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({ "revoked_other_sessions": revoked }),
        },
    )
    .await;
    Ok(Json(
        serde_json::json!({ "ok": true, "revoked_other_sessions": revoked }),
    ))
}

pub async fn list_sessions(
    State(state): State<AppState>,
    user: AuthUser,
    Query(query): Query<SessionsQuery>,
) -> ApiResult<Json<Vec<ActiveSessionInfo>>> {
    user.role.require(Role::Viewer)?;
    let now = Utc::now().timestamp();
    let show_all = query.all.unwrap_or(false);
    if show_all {
        user.role.require(Role::Admin)?;
    }
    let rows = if show_all {
        sqlx::query_as::<_, SessionRow>(
            "SELECT s.id, s.user_id, u.username, s.source_ip, s.user_agent, \
             s.created_at, s.expires_at, s.last_seen_at \
             FROM sessions s JOIN users u ON u.id = s.user_id \
             WHERE s.expires_at > ? ORDER BY s.last_seen_at DESC LIMIT 200",
        )
        .bind(now)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query_as::<_, SessionRow>(
            "SELECT s.id, s.user_id, u.username, s.source_ip, s.user_agent, \
             s.created_at, s.expires_at, s.last_seen_at \
             FROM sessions s JOIN users u ON u.id = s.user_id \
             WHERE s.user_id = ? AND s.expires_at > ? ORDER BY s.last_seen_at DESC LIMIT 100",
        )
        .bind(&user.id)
        .bind(now)
        .fetch_all(&state.db)
        .await?
    };
    Ok(Json(
        rows.into_iter()
            .map(|row| ActiveSessionInfo {
                current: row.id == user.session_id,
                id: row.id,
                user_id: row.user_id,
                username: row.username,
                source_ip: row.source_ip,
                user_agent: row.user_agent,
                created_at: row.created_at,
                expires_at: row.expires_at,
                last_seen_at: row.last_seen_at,
            })
            .collect(),
    ))
}

pub async fn revoke_session(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    user.role.require(Role::Viewer)?;
    verify_csrf(&user, &headers)?;
    if Uuid::parse_str(&session_id).is_err() {
        return Err(ApiError::bad_request("invalid session ID"));
    }
    let affected = if user.role == Role::Admin {
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&session_id)
            .execute(&state.db)
            .await?
            .rows_affected()
    } else {
        sqlx::query("DELETE FROM sessions WHERE id = ? AND user_id = ?")
            .bind(&session_id)
            .bind(&user.id)
            .execute(&state.db)
            .await?
            .rows_affected()
    };
    if affected == 0 {
        return Err(ApiError::not_found("session not found"));
    }
    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "auth.session.revoke",
            target: &session_id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({ "self_session": session_id == user.session_id }),
        },
    )
    .await;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn list_users(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Vec<UserSummary>>> {
    user.role.require(Role::Admin)?;
    let users = sqlx::query_as::<_, UserSummary>(
        "SELECT id, username, role, enabled, created_at, updated_at FROM users ORDER BY username LIMIT 200",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(users))
}

pub async fn create_user(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(request): Json<CreateUserRequest>,
) -> ApiResult<(StatusCode, Json<UserSummary>)> {
    user.role.require(Role::Admin)?;
    verify_csrf(&user, &headers)?;
    let username = request.username.trim();
    validate_username(username)?;
    if request.password.len() < 12 || request.password.len() > 4096 {
        return Err(ApiError::bad_request(
            "password must have between 12 and 4096 characters",
        ));
    }
    if request.role == Role::AiAgent {
        return Err(ApiError::bad_request(
            "ai_agent is reserved for internal service tokens",
        ));
    }
    let password_hash = hash_password(request.password)
        .await
        .map_err(ApiError::internal)?;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().timestamp();
    let role_str = request.role.as_str();
    let insert = sqlx::query(
        "INSERT INTO users(id, username, password_hash, role, enabled, created_at, updated_at) \
         VALUES(?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&id)
    .bind(username)
    .bind(password_hash)
    .bind(role_str)
    .bind(now)
    .bind(now)
    .execute(&state.db)
    .await;
    if let Err(error) = insert {
        return Err(ApiError::bad_request(format!(
            "user could not be created: {error}"
        )));
    }
    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "user.create",
            target: &id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({ "username": username, "role": role_str }),
        },
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(UserSummary {
            id,
            username: username.to_owned(),
            role: role_str.to_owned(),
            enabled: 1,
            created_at: now,
            updated_at: now,
        }),
    ))
}

pub async fn update_user(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(target_id): Path<String>,
    Json(request): Json<UpdateUserRequest>,
) -> ApiResult<Json<UserSummary>> {
    user.role.require(Role::Admin)?;
    verify_csrf(&user, &headers)?;
    if Uuid::parse_str(&target_id).is_err() {
        return Err(ApiError::bad_request("invalid user ID"));
    }
    if request.role.is_none() && request.enabled.is_none() {
        return Err(ApiError::bad_request("nothing to update"));
    }
    let existing = sqlx::query_as::<_, UserSummary>(
        "SELECT id, username, role, enabled, created_at, updated_at FROM users WHERE id = ?",
    )
    .bind(&target_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("user not found"))?;

    if target_id == user.id {
        if request.enabled == Some(false) {
            return Err(ApiError::bad_request("cannot disable your own account"));
        }
        if request.role.is_some_and(|role| role != Role::Admin) {
            return Err(ApiError::bad_request("cannot demote your own account"));
        }
    }
    if let Some(Role::AiAgent) = request.role {
        return Err(ApiError::bad_request(
            "ai_agent is reserved for internal service tokens",
        ));
    }

    let next_role = request
        .role
        .map(|role| role.as_str().to_owned())
        .unwrap_or_else(|| existing.role.clone());
    let next_enabled = request
        .enabled
        .map(|enabled| if enabled { 1_i64 } else { 0_i64 })
        .unwrap_or(existing.enabled);
    let now = Utc::now().timestamp();

    sqlx::query("UPDATE users SET role = ?, enabled = ?, updated_at = ? WHERE id = ?")
        .bind(&next_role)
        .bind(next_enabled)
        .bind(now)
        .bind(&target_id)
        .execute(&state.db)
        .await?;

    if next_enabled == 0 || next_role != existing.role {
        sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(&target_id)
            .execute(&state.db)
            .await?;
    }

    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "user.update",
            target: &target_id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({
                "username": existing.username,
                "role": next_role,
                "enabled": next_enabled == 1
            }),
        },
    )
    .await;

    Ok(Json(UserSummary {
        id: existing.id,
        username: existing.username,
        role: next_role,
        enabled: next_enabled,
        created_at: existing.created_at,
        updated_at: now,
    }))
}

pub async fn prune_expired_auth_data(pool: &SqlitePool) -> anyhow::Result<u64> {
    let now = Utc::now().timestamp();
    let expired_sessions = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected();
    let old_attempts = sqlx::query("DELETE FROM login_attempts WHERE created_at < ?")
        .bind(now - 7 * 86_400)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(expired_sessions + old_attempts)
}

pub fn verify_csrf(user: &AuthUser, headers: &HeaderMap) -> ApiResult<()> {
    let supplied = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::forbidden("missing CSRF token"))?;
    verify_csrf_token(user, supplied)
}

pub fn verify_csrf_token(user: &AuthUser, supplied: &str) -> ApiResult<()> {
    if token_hash(supplied) != token_hash(&user.csrf_token) {
        return Err(ApiError::forbidden("invalid CSRF token"));
    }
    Ok(())
}

async fn authenticate(pool: &SqlitePool, headers: &HeaderMap) -> ApiResult<AuthUser> {
    let token = cookie_value(headers, SESSION_COOKIE)
        .ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let now = Utc::now().timestamp();
    let row: Option<(String, String, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT u.id, u.username, u.role, s.id, s.csrf_token, s.last_seen_at, s.expires_at \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = ? AND s.expires_at > ? AND u.enabled = 1",
    )
    .bind(token_hash(&token))
    .bind(now)
    .fetch_optional(pool)
    .await?;
    let (id, username, role, session_id, csrf_token, last_seen_at, expires_at) =
        row.ok_or_else(|| ApiError::unauthorized("session is invalid or expired"))?;
    if now - last_seen_at > 300 {
        sqlx::query("UPDATE sessions SET last_seen_at = ? WHERE id = ?")
            .bind(now)
            .bind(&session_id)
            .execute(pool)
            .await?;
    }
    Ok(AuthUser {
        id,
        username,
        role: Role::parse(&role).ok_or_else(|| ApiError::internal("invalid stored role"))?,
        session_id,
        csrf_token,
        expires_at,
    })
}

fn resolve_client_ip(
    address: SocketAddr,
    headers: &HeaderMap,
    trusted_proxies: &[IpAddr],
) -> String {
    let peer = address.ip();
    if trusted_proxies.contains(&peer) {
        if let Some(forwarded) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .and_then(|candidate| candidate.parse::<IpAddr>().ok())
        {
            return forwarded.to_string();
        }
        if let Some(real_ip) = headers
            .get("x-real-ip")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .and_then(|candidate| candidate.parse::<IpAddr>().ok())
        {
            return real_ip.to_string();
        }
    }
    peer.to_string()
}

async fn enforce_login_rate_limit(
    pool: &SqlitePool,
    source_ip: &str,
    username: &str,
) -> ApiResult<()> {
    let since = Utc::now().timestamp() - 900;
    let ip_failures: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM login_attempts \
         WHERE source_ip = ? AND succeeded = 0 AND created_at > ?",
    )
    .bind(source_ip)
    .bind(since)
    .fetch_one(pool)
    .await?;
    if ip_failures >= 5 {
        return Err(ApiError::too_many_requests(
            "too many failed logins; try again later",
        ));
    }
    let user_failures: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM login_attempts \
         WHERE username = ? AND succeeded = 0 AND created_at > ?",
    )
    .bind(username)
    .bind(since)
    .fetch_one(pool)
    .await?;
    if user_failures >= 8 {
        return Err(ApiError::too_many_requests(
            "too many failed logins for this account; try again later",
        ));
    }
    Ok(())
}

async fn record_login_attempt(
    pool: &SqlitePool,
    source_ip: &str,
    username: &str,
    succeeded: bool,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO login_attempts(source_ip, username, succeeded, created_at) VALUES(?, ?, ?, ?)",
    )
    .bind(source_ip)
    .bind(username)
    .bind(succeeded)
    .bind(Utc::now().timestamp())
    .execute(pool)
    .await?;
    Ok(())
}

fn validate_username(username: &str) -> ApiResult<()> {
    if username.is_empty()
        || username.len() > 64
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(ApiError::bad_request(
            "username must be 1-64 characters using letters, digits, _, - or .",
        ));
    }
    Ok(())
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then(|| value.to_owned()))
}

fn session_cookie(token: &str, max_age: i64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"
    )
}

fn token_hash(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

pub fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

pub async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| hash.to_string())
            .map_err(anyhow::Error::msg)
    })
    .await?
}

async fn verify_password(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).ok().is_some_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[tokio::test]
    async fn passwords_use_salted_argon2() {
        let first = hash_password("correct horse battery staple".to_owned())
            .await
            .unwrap();
        let second = hash_password("correct horse battery staple".to_owned())
            .await
            .unwrap();
        assert_ne!(first, second);
        assert!(verify_password("correct horse battery staple".to_owned(), first).await);
        assert!(!verify_password("wrong".to_owned(), second).await);
    }

    #[test]
    fn cookie_parser_does_not_match_suffixes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("not_carobaguard_session=x; carobaguard_session=right"),
        );
        assert_eq!(
            cookie_value(&headers, SESSION_COOKIE).as_deref(),
            Some("right")
        );
    }

    #[test]
    fn role_hierarchy_denies_viewers_and_ai_agents_mutation_access() {
        assert!(Role::Admin.require(Role::Operator).is_ok());
        assert!(Role::Operator.require(Role::Operator).is_ok());
        assert!(Role::Viewer.require(Role::Operator).is_err());
        assert!(Role::AiAgent.require(Role::Viewer).is_err());
    }

    #[test]
    fn trusted_proxy_headers_are_ignored_from_untrusted_peers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        let untrusted = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 1234));
        let trusted = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234));
        assert_eq!(
            resolve_client_ip(untrusted, &headers, &[IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            "192.0.2.10"
        );
        assert_eq!(
            resolve_client_ip(trusted, &headers, &[IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            "203.0.113.9"
        );
    }
}
