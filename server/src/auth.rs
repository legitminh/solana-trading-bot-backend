use crate::crypto::{hash_token, random_token};
use crate::error::{ApiError, ApiResult};
use crate::AppState;
use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::Json;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SESSION_DAYS: i64 = 30;

pub struct AuthUser(pub Uuid);

/// A signed-in admin: an address in ADMIN_EMAILS, proven by a Google or GitHub
/// sign-in in this session. Password sessions never count, because sign-up does
/// not verify email addresses.
pub struct AdminUser(pub Uuid);

struct SessionInfo {
    user: Uuid,
    email: String,
    method: String,
}

async fn session_info(state: &AppState, token: &str) -> ApiResult<Option<SessionInfo>> {
    let row: Option<(Uuid, String, String)> = sqlx::query_as(
        "SELECT u.id, u.email, s.method FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = $1 AND s.expires_at > now()",
    ).bind(hash_token(token)).fetch_optional(&state.db).await?;
    Ok(row.map(|(user, email, method)| SessionInfo { user, email, method }))
}

async fn is_admin(state: &AppState, info: &SessionInfo) -> ApiResult<bool> {
    if info.method == "password" || !state.cfg.admin_emails.iter().any(|a| a == &info.email) {
        return Ok(false);
    }
    // The verified address came from the provider when this identity was linked.
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_identities WHERE user_id = $1 AND provider = $2 AND email = $3)")
        .bind(info.user).bind(&info.method).bind(&info.email).fetch_one(&state.db).await?)
}

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let token = bearer(&parts.headers).ok_or(ApiError::Unauthorized)?;
        let info = session_info(state, token).await?.ok_or(ApiError::Unauthorized)?;
        if !is_admin(state, &info).await? {
            return Err(ApiError::Forbidden);
        }
        Ok(AdminUser(info.user))
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let token = bearer(&parts.headers).ok_or(ApiError::Unauthorized)?;
        let user_id: Option<Uuid> =
            sqlx::query_scalar("SELECT user_id FROM sessions WHERE token_hash = $1 AND expires_at > now()")
                .bind(hash_token(token))
                .fetch_optional(&state.db)
                .await?;
        user_id.map(AuthUser).ok_or(ApiError::Unauthorized)
    }
}

#[derive(Deserialize)]
pub struct Credentials {
    email: String,
    password: String,
}

#[derive(Serialize)]
pub struct Session {
    token: String,
    user: Me,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Me {
    id: Uuid,
    email: String,
}

pub fn normalize_email(email: &str) -> ApiResult<String> {
    let email = email.trim().to_lowercase();
    let valid = email.len() <= 254
        && email.split_once('@').is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
    if !valid {
        return Err(ApiError::BadRequest("enter a valid email address".into()));
    }
    Ok(email)
}

/// Creates a session and returns its bearer token (only its hash is stored).
pub async fn create_session(state: &AppState, user_id: Uuid, method: &str) -> ApiResult<String> {
    let token = random_token();
    sqlx::query("INSERT INTO sessions (token_hash, user_id, expires_at, method) VALUES ($1, $2, now() + make_interval(days => $3), $4)")
        .bind(hash_token(&token))
        .bind(user_id)
        .bind(SESSION_DAYS as i32)
        .bind(method)
        .execute(&state.db)
        .await?;
    Ok(token)
}

async fn start_session(state: &AppState, user: Me) -> ApiResult<Json<Session>> {
    let token = create_session(state, user.id, "password").await?;
    Ok(Json(Session { token, user }))
}

pub async fn signup(State(state): State<AppState>, Json(body): Json<Credentials>) -> ApiResult<Json<Session>> {
    let email = normalize_email(&body.email)?;
    if body.password.chars().count() < 10 {
        return Err(ApiError::BadRequest("use at least 10 characters for the password".into()));
    }
    let password = body.password.clone();
    let hash = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
            .map(|h| h.to_string())
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|e| anyhow::anyhow!("hashing password: {e}"))?;

    let user: Option<Me> = sqlx::query_as(
        "INSERT INTO users (id, email, password_hash) VALUES ($1, $2, $3)
         ON CONFLICT (email) DO NOTHING RETURNING id, email",
    )
    .bind(Uuid::new_v4())
    .bind(&email)
    .bind(hash)
    .fetch_optional(&state.db)
    .await?;
    let user = user.ok_or_else(|| ApiError::Conflict("an account with this email already exists; sign in instead".into()))?;
    start_session(&state, user).await
}

pub async fn login(State(state): State<AppState>, Json(body): Json<Credentials>) -> ApiResult<Json<Session>> {
    let email = normalize_email(&body.email)?;
    let row: Option<(Uuid, Option<String>)> = sqlx::query_as("SELECT id, password_hash FROM users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&state.db)
        .await?;
    let bad = || ApiError::BadRequest("email or password is incorrect".into());
    let (id, hash) = row.ok_or_else(bad)?;
    let Some(hash) = hash else {
        return Err(ApiError::BadRequest("this account signs in with Google or GitHub".into()));
    };
    let password = body.password;
    let ok = tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
    })
    .await
    .map_err(anyhow::Error::from)?;
    if !ok {
        return Err(bad());
    }
    start_session(&state, Me { id, email }).await
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<serde_json::Value>> {
    if let Some(token) = bearer(&headers) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1").bind(hash_token(token)).execute(&state.db).await?;
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Serialize)]
pub struct MeView {
    #[serde(flatten)]
    me: Me,
    is_admin: bool,
    signed_in_with: String,
}

pub async fn me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<MeView>> {
    let token = bearer(&headers).ok_or(ApiError::Unauthorized)?;
    let info = session_info(&state, token).await?.ok_or(ApiError::Unauthorized)?;
    let is_admin = is_admin(&state, &info).await?;
    Ok(Json(MeView { me: Me { id: info.user, email: info.email }, is_admin, signed_in_with: info.method }))
}

