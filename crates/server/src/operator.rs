//! Running the server from the app.
//!
//! An **operator** used an operator token, which only someone at the machine can make:
//! a new device by registering with it, a device already on the server by presenting it
//! here. An operator chooses the ways in and who may create channels, and appoints
//! **server admins** from the devices on the server. Operators and server admins alike
//! hand out invites, approve waiting devices and remove devices, though a server admin
//! cannot remove an operator or another server admin.
//!
//! None of them has any special access to channels: those answer to their owners.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{self, Auth, Registered};
use crate::error::{ApiError, ApiResult};
use crate::password;
use crate::state::{self, AppState, Wake};
use crate::store;

#[derive(Deserialize)]
pub struct Claim {
    token: String,
}

/// `POST /v1/operator/claim`: a device already on the server presents an operator token
/// and becomes an operator, keeping its identity and its place in every channel. The
/// token is spent, exactly as when a new device registers with it. A device still
/// waiting for approval is let in by it too.
///
/// Only an operator token does anything here. An invite to the server is refused and
/// stays good for whoever it was meant for. A device that is an operator already is told
/// so, and the token is left unspent.
pub async fn claim(
    State(state): State<AppState>,
    Registered(auth): Registered,
    Json(body): Json<Claim>,
) -> ApiResult<Json<Value>> {
    let device = auth.device.clone();
    let settings = state
        .store
        .run(move |db| {
            let tx = db.transaction()?;
            if !auth.operator {
                if !state::is_operator_token(&tx, &body.token)? {
                    return Err(auth::NOT_ACCEPTED);
                }
                store::delete_meta(&tx, "operator_token")?;
                tx.execute(
                    "UPDATE devices SET operator = 1, admin = 0, status = 'active' WHERE id = ?1",
                    [&auth.device],
                )?;
            }
            let settings = store::load_settings(&tx)?;
            tx.commit()?;
            Ok(settings)
        })
        .await?;
    Ok(Json(Auth { device, operator: true, admin: false }.roles(&settings)))
}

fn settings_json(settings: &store::Settings) -> Json<Value> {
    Json(json!({
        "open": settings.open,
        "tokens": settings.tokens,
        "approval": settings.approval,
        "password": settings.password_hash.is_some(),
        "anyone_creates": settings.anyone_creates,
    }))
}

/// `GET /v1/operator/settings`
pub async fn get_settings(State(state): State<AppState>, auth: Auth) -> ApiResult<Json<Value>> {
    auth.require_operator()?;
    let settings = state.store.run(|db| Ok(store::load_settings(db)?)).await?;
    Ok(settings_json(&settings))
}

#[derive(Deserialize)]
pub struct WaysIn {
    open: bool,
    tokens: bool,
    approval: bool,
    /// Left as it is when absent.
    #[serde(default)]
    anyone_creates: Option<bool>,
}

/// `PUT /v1/operator/settings`
pub async fn put_settings(
    State(state): State<AppState>,
    auth: Auth,
    Json(body): Json<WaysIn>,
) -> ApiResult<Json<Value>> {
    auth.require_operator()?;
    let settings = state
        .store
        .run(move |db| {
            let mut settings = store::load_settings(db)?;
            settings.open = body.open;
            settings.tokens = body.tokens;
            settings.approval = body.approval;
            let before = settings.anyone_creates;
            settings.anyone_creates = body.anyone_creates.unwrap_or(before);
            store::save_settings(db, &settings)?;
            // Who may create channels has changed for everyone: their phones ask again.
            let everyone: Vec<String> = if settings.anyone_creates == before {
                Vec::new()
            } else {
                let mut query = db.prepare("SELECT id FROM devices")?;
                query.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            Ok((settings, everyone))
        })
        .await?;
    let (settings, everyone) = settings;
    state.wake_all(&everyone, Wake::Changed);
    Ok(settings_json(&settings))
}

#[derive(Deserialize)]
pub struct NewPassword {
    /// `null` removes the password.
    password: Option<String>,
}

/// `PUT /v1/operator/password`
pub async fn put_password(
    State(state): State<AppState>,
    auth: Auth,
    Json(body): Json<NewPassword>,
) -> ApiResult<StatusCode> {
    auth.require_operator()?;
    let hash = match body.password {
        None => None,
        Some(password) if password.is_empty() || password.len() > 256 => {
            return Err(ApiError::bad("password must be 1 to 256 bytes"));
        }
        Some(password) => Some(
            tokio::task::spawn_blocking(move || password::hash(&password))
                .await
                .ok()
                .flatten()
                .ok_or(ApiError::internal())?,
        ),
    };
    state
        .store
        .run(move |db| {
            let mut settings = store::load_settings(db)?;
            settings.password_hash = hash;
            store::save_settings(db, &settings)?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct NewInvite {
    #[serde(default = "one")]
    pub uses: i64,
    /// Seconds until the invite stops working.
    #[serde(default = "one_day")]
    pub ttl: i64,
}

fn one() -> i64 {
    1
}

fn one_day() -> i64 {
    86_400
}

impl NewInvite {
    pub fn check(&self) -> ApiResult<()> {
        if (1..=10_000).contains(&self.uses) && (60..=366 * 86_400).contains(&self.ttl) {
            Ok(())
        } else {
            Err(ApiError::bad("uses must be 1 to 10000 and ttl 60 seconds to 366 days"))
        }
    }
}

/// `POST /v1/operator/invites`: a token that lets devices register.
pub async fn new_invite(
    State(state): State<AppState>,
    auth: Auth,
    Json(body): Json<NewInvite>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    auth.require_staff()?;
    body.check()?;
    let expires = state.clock.now() + body.ttl;
    let token = state.store.run(move |db| Ok(store::create_token(db, "server", body.uses, expires, None)?)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "token": token, "expires": expires }))))
}

/// `GET /v1/operator/devices`
pub async fn devices(State(state): State<AppState>, auth: Auth) -> ApiResult<Json<Value>> {
    auth.require_staff()?;
    let devices = state
        .store
        .run(|db| {
            let mut query = db.prepare("SELECT id, status, operator, admin FROM devices ORDER BY id")?;
            let rows = query
                .query_map([], |row| {
                    Ok(json!({
                        "device_id": row.get::<_, String>(0)?,
                        "status": row.get::<_, String>(1)?,
                        "operator": row.get::<_, bool>(2)?,
                        "admin": row.get::<_, bool>(3)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            Ok(rows)
        })
        .await?;
    Ok(Json(json!({ "devices": devices })))
}

/// `POST /v1/operator/devices/{device}/approve`
pub async fn approve(State(state): State<AppState>, auth: Auth, Path(device): Path<String>) -> ApiResult<StatusCode> {
    auth.require_staff()?;
    let changed = state
        .store
        .run(move |db| Ok(db.execute("UPDATE devices SET status = 'active' WHERE id = ?1", params![device])?))
        .await?;
    if changed == 0 { Err(ApiError::not_found()) } else { Ok(StatusCode::NO_CONTENT) }
}

/// `DELETE /v1/operator/devices/{device}`: remove a device from the server. A server
/// admin cannot remove an operator or another server admin.
pub async fn remove(State(state): State<AppState>, auth: Auth, Path(device): Path<String>) -> ApiResult<StatusCode> {
    auth.require_staff()?;
    if device == auth.device {
        return Err(ApiError::conflict("to remove yourself, delete your own device"));
    }
    let now = state.clock.now();
    let affected = state
        .store
        .run(move |db| {
            let staff: Option<bool> = db
                .query_row("SELECT operator OR admin FROM devices WHERE id = ?1", [&device], |row| row.get(0))
                .optional()?;
            if staff == Some(true) && !auth.operator {
                return Err(ApiError::forbidden("only an operator can remove someone who helps run this server"));
            }
            auth::delete_device(db, &device, &[], &[], now)
        })
        .await?;
    state.wake_all(&affected, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Appoint {
    admin: bool,
}

/// `PUT /v1/operator/devices/{device}/admin`: an operator makes a device a server admin,
/// or takes that away again.
pub async fn appoint(
    State(state): State<AppState>,
    auth: Auth,
    Path(device): Path<String>,
    Json(body): Json<Appoint>,
) -> ApiResult<StatusCode> {
    auth.require_operator()?;
    let woken = device.clone();
    let changed = state
        .store
        .run(move |db| {
            Ok(db.execute(
                "UPDATE devices SET admin = ?2 WHERE id = ?1 AND status = 'active'",
                params![device, body.admin],
            )?)
        })
        .await?;
    if changed == 0 {
        return Err(ApiError::not_found());
    }
    state.wake(&woken, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}
