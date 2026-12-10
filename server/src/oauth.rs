//! Sign in with Google or GitHub: OAuth 2.0 authorization code flow with PKCE.
//!
//! `/api/auth/{provider}/start` stores a single-use state + PKCE verifier and
//! redirects to the provider. `/api/auth/{provider}/callback` exchanges the code,
//! reads the account's id and verified email, finds or creates the user, and
//! redirects to `{FRONTEND_URL}/auth/callback#token=…` (a fragment, so the token
//! never reaches a server log). Redirect targets are fixed by config, never by
//! the request.

use crate::auth::{create_session, normalize_email};
use crate::crypto::random_token;
use crate::error::{ApiError, ApiResult};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::response::Redirect;
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Google,
    GitHub,
}

pub struct Provider {
    pub kind: Kind,
    pub client_id: String,
    pub client_secret: String,
    auth_url: String,
    token_url: String,
    /// Google: the userinfo URL. GitHub: the REST API base URL.
    api_url: String,
}

impl Provider {
    /// Reads `{GOOGLE|GITHUB}_CLIENT_ID` and `_CLIENT_SECRET`; endpoint URLs can be
    /// overridden (`_AUTH_URL`, `_TOKEN_URL`, `_API_URL`) for tests.
    fn from_env(kind: Kind) -> Option<Self> {
        let prefix = match kind { Kind::Google => "GOOGLE", Kind::GitHub => "GITHUB" };
        let var = |k: &str| std::env::var(format!("{prefix}_{k}")).ok().filter(|v| !v.trim().is_empty());
        let (auth, token, api) = match kind {
            Kind::Google => ("https://accounts.google.com/o/oauth2/v2/auth", "https://oauth2.googleapis.com/token", "https://openidconnect.googleapis.com/v1/userinfo"),
            Kind::GitHub => ("https://github.com/login/oauth/authorize", "https://github.com/login/oauth/access_token", "https://api.github.com"),
        };
        Some(Self {
            kind,
            client_id: var("CLIENT_ID")?,
            client_secret: var("CLIENT_SECRET")?,
            auth_url: var("AUTH_URL").unwrap_or_else(|| auth.into()),
            token_url: var("TOKEN_URL").unwrap_or_else(|| token.into()),
            api_url: var("API_URL").unwrap_or_else(|| api.into()),
        })
    }

    pub fn name(&self) -> &'static str {
        match self.kind { Kind::Google => "google", Kind::GitHub => "github" }
    }

    fn label(&self) -> &'static str {
        match self.kind { Kind::Google => "Google", Kind::GitHub => "GitHub" }
    }

    fn scope(&self) -> &'static str {
        match self.kind { Kind::Google => "openid email", Kind::GitHub => "read:user user:email" }
    }
}

pub struct OAuthConfig {
    pub providers: Vec<Provider>,
    /// Public base URL of this API, for the callback (`{api}/api/auth/{provider}/callback`).
    pub api_base: String,
    /// Where the browser lands after sign-in.
    pub frontend_url: String,
}

impl OAuthConfig {
    pub fn from_env() -> Self {
        let trim = |s: String| s.trim_end_matches('/').to_string();
        Self {
            providers: [Kind::Google, Kind::GitHub].into_iter().filter_map(Provider::from_env).collect(),
            api_base: trim(std::env::var("PUBLIC_API_URL").unwrap_or_else(|_| "http://localhost:8080".into())),
            frontend_url: trim(std::env::var("FRONTEND_URL").unwrap_or_else(|_| "http://localhost:5180".into())),
        }
    }

    fn get(&self, name: &str) -> ApiResult<&Provider> {
        self.providers.iter().find(|p| p.name() == name).ok_or(ApiError::NotFound)
    }

    fn redirect_uri(&self, p: &Provider) -> String {
        format!("{}/api/auth/{}/callback", self.api_base, p.name())
    }

    fn back_to_app(&self, fragment: &str) -> Redirect {
        Redirect::to(&format!("{}/auth/callback#{fragment}", self.frontend_url))
    }
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn enc(s: &str) -> String {
    // Minimal application/x-www-form-urlencoded encoding for query values.
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub async fn start(State(state): State<AppState>, Path(provider): Path<String>) -> ApiResult<Redirect> {
    let p = state.oauth.get(&provider)?;
    let csrf = random_token();
    let verifier = format!("{}{}", random_token(), random_token());
    let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
    sqlx::query("DELETE FROM oauth_states WHERE created_at < now() - interval '10 minutes'").execute(&state.db).await?;
    sqlx::query("INSERT INTO oauth_states (state, provider, code_verifier) VALUES ($1, $2, $3)")
        .bind(&csrf)
        .bind(p.name())
        .bind(&verifier)
        .execute(&state.db)
        .await?;
    let mut url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        p.auth_url,
        enc(&p.client_id),
        enc(&state.oauth.redirect_uri(p)),
        enc(p.scope()),
        enc(&csrf),
        challenge
    );
    if p.kind == Kind::Google {
        url.push_str("&prompt=select_account");
    }
    Ok(Redirect::to(&url))
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn callback(State(state): State<AppState>, Path(provider): Path<String>, Query(q): Query<CallbackQuery>) -> Redirect {
    let oauth = &state.oauth;
    match finish(&state, &provider, q).await {
        Ok(token) => oauth.back_to_app(&format!("token={token}")),
        Err(e) => {
            let msg = match &e {
                ApiError::Internal(err) => {
                    tracing::warn!("oauth {provider}: {err:#}");
                    "sign-in failed; try again".to_string()
                }
                other => other.to_string(),
            };
            oauth.back_to_app(&format!("error={}", enc(&msg)))
        }
    }
}

struct Profile {
    subject: String,
    email: Option<String>,
}

async fn finish(state: &AppState, provider: &str, q: CallbackQuery) -> ApiResult<String> {
    let p = state.oauth.get(provider)?;
    if let Some(err) = q.error {
        return Err(ApiError::BadRequest(if err == "access_denied" { format!("{} sign-in was cancelled", p.label()) } else { format!("{} returned {err}", p.label()) }));
    }
    let (Some(code), Some(csrf)) = (q.code, q.state) else {
        return Err(ApiError::BadRequest("the sign-in link is incomplete; start again".into()));
    };
    let verifier: Option<String> = sqlx::query_scalar(
        "DELETE FROM oauth_states WHERE state = $1 AND provider = $2 AND created_at > now() - interval '10 minutes' RETURNING code_verifier",
    )
    .bind(&csrf)
    .bind(p.name())
    .fetch_optional(&state.db)
    .await?;
    let verifier = verifier.ok_or_else(|| ApiError::BadRequest("the sign-in attempt expired; start again".into()))?;

    let http = reqwest::Client::builder().user_agent("tallyhand-agent-server/0.1").build().map_err(anyhow::Error::from)?;
    let access_token = exchange_code(&http, p, &state.oauth.redirect_uri(p), &code, &verifier).await?;
    let profile = fetch_profile(&http, p, &access_token).await?;
    let user_id = find_or_create_user(state, p, profile).await?;
    create_session(state, user_id, p.name()).await
}

async fn exchange_code(http: &reqwest::Client, p: &Provider, redirect_uri: &str, code: &str, verifier: &str) -> ApiResult<String> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        error: Option<String>,
        error_description: Option<String>,
    }
    let res: TokenResponse = http
        .post(&p.token_url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", &p.client_id),
            ("client_secret", &p.client_secret),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .map_err(anyhow::Error::from)?
        .json()
        .await
        .map_err(anyhow::Error::from)?;
    res.access_token.ok_or_else(|| {
        ApiError::Internal(anyhow::anyhow!("token exchange: {} {}", res.error.unwrap_or_default(), res.error_description.unwrap_or_default()))
    })
}

async fn fetch_profile(http: &reqwest::Client, p: &Provider, token: &str) -> ApiResult<Profile> {
    let get = |url: String| http.get(url).bearer_auth(token).header("accept", "application/json").send();
    let json = |r: reqwest::Response| async move { r.error_for_status()?.json::<serde_json::Value>().await };
    match p.kind {
        Kind::Google => {
            let v = json(get(p.api_url.clone()).await.map_err(anyhow::Error::from)?).await.map_err(anyhow::Error::from)?;
            let subject = v["sub"].as_str().ok_or_else(|| anyhow::anyhow!("userinfo has no sub"))?.to_string();
            let verified = v["email_verified"].as_bool().unwrap_or(false);
            Ok(Profile { subject, email: v["email"].as_str().filter(|_| verified).map(str::to_string) })
        }
        Kind::GitHub => {
            let user = json(get(format!("{}/user", p.api_url)).await.map_err(anyhow::Error::from)?).await.map_err(anyhow::Error::from)?;
            let subject = user["id"].as_i64().ok_or_else(|| anyhow::anyhow!("GitHub user has no id"))?.to_string();
            // /user only shows a public email; /user/emails says which ones are verified.
            let emails = json(get(format!("{}/user/emails", p.api_url)).await.map_err(anyhow::Error::from)?).await.map_err(anyhow::Error::from)?;
            let list = emails.as_array().cloned().unwrap_or_default();
            let verified = |e: &&serde_json::Value| e["verified"].as_bool() == Some(true);
            let email = list
                .iter()
                .filter(verified)
                .find(|e| e["primary"].as_bool() == Some(true))
                .or_else(|| list.iter().find(verified))
                .and_then(|e| e["email"].as_str())
                .map(str::to_string);
            Ok(Profile { subject, email })
        }
    }
}

/// An existing identity signs in; otherwise a verified email links to the
/// account that already uses it, or a new account is created.
async fn find_or_create_user(state: &AppState, p: &Provider, profile: Profile) -> ApiResult<Uuid> {
    let existing: Option<Uuid> = sqlx::query_scalar("SELECT user_id FROM user_identities WHERE provider = $1 AND provider_user_id = $2")
        .bind(p.name())
        .bind(&profile.subject)
        .fetch_optional(&state.db)
        .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let email = profile
        .email
        .as_deref()
        .map(normalize_email)
        .transpose()?
        .ok_or_else(|| ApiError::BadRequest(format!("your {} account has no verified email address", p.label())))?;

    let mut tx = state.db.begin().await?;
    let user_id: Uuid = match sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE email = $1 FOR UPDATE").bind(&email).fetch_optional(&mut *tx).await? {
        Some(id) => {
            // The account was made with a password but its email was never verified, so
            // whoever set that password may not own the address. Now that the owner has
            // proven it, the password and every existing session stop working.
            let first_identity: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM user_identities WHERE user_id = $1)")
                .bind(id).fetch_one(&mut *tx).await?;
            if first_identity {
                sqlx::query("UPDATE users SET password_hash = NULL WHERE id = $1").bind(id).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM sessions WHERE user_id = $1").bind(id).execute(&mut *tx).await?;
            }
            id
        }
        None => {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO users (id, email, password_hash) VALUES ($1, $2, NULL)").bind(id).bind(&email).execute(&mut *tx).await?;
            id
        }
    };
    sqlx::query("INSERT INTO user_identities (provider, provider_user_id, user_id, email) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
        .bind(p.name())
        .bind(&profile.subject)
        .bind(user_id)
        .bind(&email)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(user_id)
}
