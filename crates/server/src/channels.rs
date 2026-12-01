//! Channels: owner-signed settings, the signed member list (roster), invites and join
//! requests.
//!
//! A channel's owner signs its settings, and in them names its **admins**. The member
//! list is signed by the owner or by one of those admins, so they are who lets people
//! in and takes them out. Only the owner changes the settings, names admins or deletes
//! the channel, and nobody but the owner can take the owner or an admin off the list.
//!
//! The server checks every record against the signer's key before storing it, but the
//! real protection is that phones check too: nothing here lets the server add a member,
//! keep a removed one, make an admin, or change a channel's settings. Nor can it get a
//! member dropped: a phone drops one unasked only on that member's own signed word
//! (`records::Leave`), which the server keeps and hands on but cannot make.
//!
//! It works the other way round as well. A phone gives up a channel's keys only when
//! shown a signature for it: the roster that dropped it, or the owner's word that the
//! channel is deleted (`records::Closed`). This server keeps those for the phones
//! concerned (`removals`) and cannot make them either.

use std::collections::HashSet;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use deaddrop_core::encoding::{ID_LEN, b64, is_base32};
use deaddrop_core::keys::DEVICE_ID_LEN;
use deaddrop_core::records::{ChannelRecord, Roster, Signed, open_roster};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Auth;
use crate::error::{ApiError, ApiResult};
use crate::operator::NewInvite;
use crate::state::{AppState, Wake};
use crate::store;

const MAX_MEMBERS: usize = 1000;
const MAX_ADMINS: usize = 50;
/// A sanity bound only (a century); how long messages wait is the channel owner's choice.
const MAX_MAX_AGE: u64 = 100 * 366 * 86_400;

const NOT_OWNER: ApiError = ApiError::forbidden("only the channel owner can do that");
const NOT_MANAGER: ApiError = ApiError::forbidden("only the channel's owner or one of its admins can do that");
const BAD_CHANNEL: ApiError = ApiError::bad("channel record is not valid or not signed by its owner");
const BAD_ROSTER: ApiError =
    ApiError::bad("roster is not valid, is not signed by whoever sent it, or leaves out the owner or an admin");

fn valid_name(name: &str, max_chars: usize) -> bool {
    let count = name.chars().count();
    count >= 1 && count <= max_chars && name.trim() == name && !name.chars().any(char::is_control)
}

fn check_channel(record: &ChannelRecord) -> ApiResult<()> {
    let mut admins = HashSet::new();
    let ok = is_base32(&record.id, ID_LEN)
        && valid_name(&record.name, 64)
        && (1..=MAX_MAX_AGE).contains(&record.max_age)
        && (1..=i64::MAX as u64).contains(&record.version)
        && record.admins.len() <= MAX_ADMINS
        && record
            .admins
            .iter()
            .all(|admin| is_base32(admin, DEVICE_ID_LEN) && *admin != record.owner && admins.insert(admin.as_str()));
    if ok { Ok(()) } else { Err(BAD_CHANNEL) }
}

/// Checks a roster's own shape: no device or name twice (names compared without regard
/// to case), and a sensible size. That it is this channel's, and lists the owner and
/// every admin, is `records::open_roster`'s to check.
fn check_roster(roster: &Roster) -> ApiResult<()> {
    let mut devices = HashSet::new();
    let mut names = HashSet::new();
    let ok = (1..=i64::MAX as u64).contains(&roster.version)
        && (1..=MAX_MEMBERS).contains(&roster.members.len())
        && roster.members.iter().all(|member| {
            valid_name(&member.name, 32)
                && devices.insert(member.device.as_str())
                && names.insert(member.name.to_lowercase())
        });
    if ok { Ok(()) } else { Err(BAD_ROSTER) }
}

struct Channel {
    owner: String,
    version: u64,
    roster_version: u64,
    /// The owner's record as it stands, and as it was signed.
    record: ChannelRecord,
    signed: Signed,
}

fn load(db: &Connection, channel: &str) -> ApiResult<Channel> {
    let found = db
        .query_row(
            "SELECT owner, version, roster_version, record, signature FROM channels WHERE id = ?1",
            [channel],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)? as u64,
                    Signed { record: row.get(3)?, signature: row.get(4)? },
                ))
            },
        )
        .optional()?;
    let (owner, version, roster_version, signed) = found.ok_or(ApiError::not_found())?;
    // It was checked against the owner's key when it was stored.
    let record = serde_json::from_str(&signed.record).map_err(|_| ApiError::internal())?;
    Ok(Channel { owner, version, roster_version, record, signed })
}

fn load_as_owner(db: &Connection, channel: &str, device: &str) -> ApiResult<Channel> {
    let found = load(db, channel)?;
    if found.owner == device { Ok(found) } else { Err(NOT_OWNER) }
}

/// For what the owner and the admins may both do. An admin who has left is one no longer.
fn load_as_manager(db: &Connection, channel: &str, device: &str) -> ApiResult<Channel> {
    let found = load(db, channel)?;
    if found.record.manages(device) && store::is_member(db, channel, device)? { Ok(found) } else { Err(NOT_MANAGER) }
}

/// The device whose phone is shown, and checks, a request made with a given invite.
fn maker_or_owner<'a>(maker: &'a Option<String>, owner: &'a str) -> &'a str {
    maker.as_deref().unwrap_or(owner)
}

fn owner_key(db: &Connection, owner: &str) -> ApiResult<Vec<u8>> {
    store::signing_key(db, owner)?.ok_or(ApiError::internal())
}

#[derive(Deserialize)]
pub struct Create {
    channel: Signed,
    roster: Signed,
}

/// `POST /v1/channels`: the caller becomes the owner and, so far, the only member.
///
/// Unless the operator has said anyone may, only operators and server admins can.
pub async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let id = state
        .store
        .run(move |db| {
            if !(auth.operator || auth.admin || store::load_settings(db)?.anyone_creates) {
                return Err(ApiError::forbidden("only the people who run this server can create channels on it"));
            }
            let key = owner_key(db, &auth.device)?;
            let record: ChannelRecord = body.channel.open(&key).map_err(|_| BAD_CHANNEL)?;
            check_channel(&record)?;
            if record.owner != auth.device {
                return Err(BAD_CHANNEL);
            }
            let roster = open_roster(&record, &key, &body.roster).map_err(|_| BAD_ROSTER)?;
            check_roster(&roster)?;
            if roster.members.len() != 1 {
                return Err(ApiError::bad("a new channel starts with only its owner"));
            }
            let tx = db.transaction()?;
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO channels
                    (id, owner, record, signature, version, max_age, roster, roster_sig, roster_version, roster_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    record.id,
                    auth.device,
                    body.channel.record,
                    body.channel.signature,
                    record.version as i64,
                    record.max_age as i64,
                    body.roster.record,
                    body.roster.signature,
                    roster.version as i64,
                    key,
                ],
            )?;
            if inserted == 0 {
                return Err(ApiError::conflict("that channel ID is taken"));
            }
            tx.execute("INSERT INTO members (channel, device) VALUES (?1, ?2)", [&record.id, &auth.device])?;
            tx.commit()?;
            Ok(record.id)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
}

/// `GET /v1/channels`: the caller's channels, the join requests they have open, and
/// the proof for each channel they have been taken out of (or that has been deleted)
/// since they last said they had seen it: the owner's key with either the owner's
/// signed `closed`, or the `roster` that dropped them together with the key it was
/// signed with (`roster_key`) and the owner's `channel` record that says whose
/// signature counts.
///
/// `me` is what the caller is on this server: an operator, a server admin, and whether
/// it may create channels. Every phone asks this each time it collects, so that is
/// where it learns of a change.
pub async fn mine(State(state): State<AppState>, auth: Auth) -> ApiResult<Json<Value>> {
    let (channels, requests, removed, me) = state
        .store
        .run(move |db| {
            let me = auth.roles(&store::load_settings(db)?);
            let mut query = db.prepare(
                "SELECT c.id, c.owner = ?1, c.version, c.roster_version
                 FROM members m JOIN channels c ON c.id = m.channel
                 WHERE m.device = ?1 AND m.gone = 0 ORDER BY c.id",
            )?;
            let channels = query
                .query_map([&auth.device], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "owner": row.get::<_, bool>(1)?,
                        "version": row.get::<_, i64>(2)?,
                        "roster_version": row.get::<_, i64>(3)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            let mut query = db.prepare("SELECT channel FROM join_requests WHERE device = ?1 ORDER BY channel")?;
            let requests =
                query.query_map([&auth.device], |row| row.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
            let mut query = db.prepare(
                "SELECT channel, owner_key, closed, record, signature, signer_key, channel_record, channel_sig
                 FROM removals WHERE device = ?1 ORDER BY channel",
            )?;
            let removed = query
                .query_map([&auth.device], |row| {
                    let kind = if row.get::<_, bool>(2)? { "closed" } else { "roster" };
                    let mut proof = json!({
                        "id": row.get::<_, String>(0)?,
                        "owner_key": b64(&row.get::<_, Vec<u8>>(1)?),
                    });
                    proof[kind] = json!({ "record": row.get::<_, String>(3)?, "signature": row.get::<_, String>(4)? });
                    if let Some(key) = row.get::<_, Option<Vec<u8>>>(5)? {
                        proof["roster_key"] = json!(b64(&key));
                    }
                    if let (Some(record), Some(signature)) =
                        (row.get::<_, Option<String>>(6)?, row.get::<_, Option<String>>(7)?)
                    {
                        proof["channel"] = json!({ "record": record, "signature": signature });
                    }
                    Ok(proof)
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            Ok((channels, requests, removed, me))
        })
        .await?;
    Ok(Json(json!({ "channels": channels, "requests": requests, "removed": removed, "me": me })))
}

/// `DELETE /v1/channels/{channel}/removal`: the caller has seen the proof that it is
/// out of this channel, and the server need keep it no longer.
pub async fn seen_removal(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
) -> ApiResult<StatusCode> {
    state
        .store
        .run(move |db| {
            db.execute("DELETE FROM removals WHERE channel = ?1 AND device = ?2", [&channel, &auth.device])?;
            store::checkpoint(db)?;
            Ok(StatusCode::NO_CONTENT)
        })
        .await
}

/// `GET /v1/channels/{channel}`: the signed channel record and the owner's key, for
/// anyone on the server who knows the channel's ID (they are unguessable). A joiner
/// compares the owner's key with the fingerprint in their invite.
pub async fn show(State(state): State<AppState>, auth: Auth, Path(channel): Path<String>) -> ApiResult<Json<Value>> {
    state
        .store
        .run(move |db| {
            let found: Option<(String, String, String, i64)> = db
                .query_row(
                    "SELECT record, signature, owner, roster_version FROM channels WHERE id = ?1",
                    [&channel],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let (record, signature, owner, roster_version) = found.ok_or(ApiError::not_found())?;
            Ok(Json(json!({
                "channel": { "record": record, "signature": signature },
                "owner_key": b64(&owner_key(db, &owner)?),
                "roster_version": roster_version,
                "member": store::is_member(db, &channel, &auth.device)?,
            })))
        })
        .await
}

#[derive(Deserialize)]
pub struct Update {
    channel: Signed,
    /// A new member list to put in force with the record, in one step.
    #[serde(default)]
    roster: Option<Signed>,
}

/// `PUT /v1/channels/{channel}`: the owner replaces the channel record (name, maximum
/// message age, admins). A new maximum message age applies to messages already queued
/// too.
///
/// The member list in force must stand under the new record: signed by the owner or
/// someone the record names as an admin, and listing every admin. When it would not
/// (the admin who signed it is one no longer, or an admin is being taken out of the
/// channel as well), the owner sends a new `roster` along, and the two change together,
/// so that no phone is ever shown one without the other.
///
/// The invites of anyone who stops being an admin stop working, and whoever was still
/// asking with one is no longer asking: only that admin's phone could have checked them.
pub async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    Json(body): Json<Update>,
) -> ApiResult<StatusCode> {
    let now = state.clock.now();
    let affected = state
        .store
        .run(move |db| {
            let current = load_as_owner(db, &channel, &auth.device)?;
            let key = owner_key(db, &auth.device)?;
            let record: ChannelRecord = body.channel.open(&key).map_err(|_| BAD_CHANNEL)?;
            check_channel(&record)?;
            if record.id != channel || record.owner != auth.device {
                return Err(BAD_CHANNEL);
            }
            if record.version <= current.version {
                return Err(ApiError::conflict("channel version must go up"));
            }
            let tx = db.transaction()?;
            tx.execute(
                "UPDATE channels SET record = ?2, signature = ?3, version = ?4, max_age = ?5 WHERE id = ?1",
                params![
                    channel,
                    body.channel.record,
                    body.channel.signature,
                    record.version as i64,
                    record.max_age as i64
                ],
            )?;
            tx.execute(
                "UPDATE messages SET expires = created + ?2 WHERE channel = ?1",
                params![channel, record.max_age as i64],
            )?;
            let mut affected = store::member_devices(&tx, &channel)?;
            match &body.roster {
                Some(roster) => affected.extend(store_roster(&tx, &channel, &auth.device, roster, now)?),
                None => {
                    let (roster, signature, signer): (String, String, Option<Vec<u8>>) = tx.query_row(
                        "SELECT roster, roster_sig, roster_key FROM channels WHERE id = ?1",
                        [&channel],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?;
                    let in_force = Signed { record: roster, signature };
                    if open_roster(&record, signer.as_deref().unwrap_or(&key), &in_force).is_err() {
                        return Err(ApiError::conflict(
                            "the member list in force would not stand under that record: send a new one with it",
                        ));
                    }
                }
            }
            for former in current.record.admins.iter().filter(|admin| !record.admins.contains(admin)) {
                tx.execute("DELETE FROM tokens WHERE scope = ?1 AND maker = ?2", [&channel, former])?;
                let asking: Vec<String> = {
                    let mut query = tx.prepare("SELECT device FROM join_requests WHERE channel = ?1 AND maker = ?2")?;
                    query.query_map([&channel, former], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
                };
                tx.execute("DELETE FROM join_requests WHERE channel = ?1 AND maker = ?2", [&channel, former])?;
                affected.extend(asking);
            }
            tx.commit()?;
            store::checkpoint(db)?;
            Ok(affected)
        })
        .await?;
    state.wake_all(&affected, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Closing {
    closed: Signed,
}

/// `DELETE /v1/channels/{channel}`: the owner deletes the channel and its queue.
///
/// The body is `{"closed": ...}`, the owner's signed [`deaddrop_core::records::Closed`].
/// It is all that is kept of the channel, for each member's phone to check before it
/// gives up the channel's keys. Versions up to 0.1.1 send no body: the members' phones
/// then have only this server's word that the channel is gone, and keep it until the
/// person holding the phone removes it.
pub async fn destroy(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    const BAD_CLOSED: ApiError = ApiError::bad("closed is not valid or not signed by the channel owner");
    let closing: Option<Closing> =
        if body.is_empty() { None } else { Some(serde_json::from_slice(&body).map_err(|_| BAD_CLOSED)?) };
    let now = state.clock.now();
    let members = state
        .store
        .run(move |db| {
            load_as_owner(db, &channel, &auth.device)?;
            let key = owner_key(db, &auth.device)?;
            let closed = closing.as_ref().map(|closing| &closing.closed);
            if closed.is_some_and(|closed| !store::is_closure(&channel, &key, closed)) {
                return Err(BAD_CLOSED);
            }
            let members = store::member_devices(db, &channel)?;
            let tx = db.transaction()?;
            store::close_channel(&tx, &channel, &key, closed, now)?;
            tx.execute("DELETE FROM channels WHERE id = ?1", [&channel])?;
            tx.execute("DELETE FROM tokens WHERE scope = ?1", [&channel])?;
            tx.commit()?;
            store::checkpoint(db)?;
            Ok(members)
        })
        .await?;
    state.wake_all(&members, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/channels/{channel}/invites`: the owner or an admin makes a token that
/// lets a device ask to join. A request made with it is shown to whoever made it.
pub async fn new_invite(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    Json(body): Json<NewInvite>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    body.check()?;
    let expires = state.clock.now() + body.ttl;
    let token = state
        .store
        .run(move |db| {
            load_as_manager(db, &channel, &auth.device)?;
            Ok(store::create_token(db, &channel, body.uses, expires, Some(&auth.device))?)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "token": token, "expires": expires }))))
}

#[derive(Deserialize)]
pub struct Ask {
    token: String,
    /// The name the device would like to go by in this channel.
    name: String,
    /// `keys::join_stamp`, made with the secret in the invite: proof, for the phone that
    /// made the invite, that this device and name come from someone holding it. Kept
    /// and handed to that phone; this server has no means of checking it.
    stamp: String,
}

/// `POST /v1/channels/{channel}/join-requests`: ask to join, with a channel invite.
pub async fn ask(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    Json(body): Json<Ask>,
) -> ApiResult<StatusCode> {
    if !valid_name(&body.name, 32) {
        return Err(ApiError::bad("name must be 1 to 32 characters"));
    }
    if body.stamp.is_empty() || body.stamp.len() > 64 {
        return Err(ApiError::bad("a request to join carries the invite's stamp"));
    }
    let now = state.clock.now();
    let inviter = state
        .store
        .run(move |db| {
            // An unknown channel and a bad invite look the same from outside.
            const REFUSED: ApiError = ApiError::forbidden("invite not accepted");
            let tx = db.transaction()?;
            let owner: Option<String> =
                tx.query_row("SELECT owner FROM channels WHERE id = ?1", [&channel], |row| row.get(0)).optional()?;
            let Some(owner) = owner else { return Err(REFUSED) };
            if store::is_member(&tx, &channel, &auth.device)? {
                return Err(ApiError::conflict("already a member"));
            }
            let maker = store::token_maker(&tx, &body.token)?;
            if !store::consume_token(&tx, &channel, &body.token, now)? {
                return Err(REFUSED);
            }
            tx.execute(
                "INSERT INTO join_requests (channel, device, name, stamp, maker) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (channel, device) DO UPDATE SET name = ?3, stamp = ?4, maker = ?5",
                params![channel, auth.device, body.name, body.stamp, maker],
            )?;
            tx.commit()?;
            Ok(maker_or_owner(&maker, &owner).to_owned())
        })
        .await?;
    state.wake(&inviter, Wake::Changed);
    Ok(StatusCode::ACCEPTED)
}

/// `GET /v1/channels/{channel}/join-requests`: for the owner and the admins, each of
/// whom is shown the requests made with their own invites, with each asker's stamp
/// (which their phone checks before it will let anyone in) and keys.
pub async fn requests(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
) -> ApiResult<Json<Value>> {
    let requests = state
        .store
        .run(move |db| {
            let current = load_as_manager(db, &channel, &auth.device)?;
            let mut query = db.prepare(
                "SELECT d.id, r.name, d.signing_key, d.agreement_key, d.agreement_sig, r.stamp
                 FROM join_requests r JOIN devices d ON d.id = r.device
                 WHERE r.channel = ?1 AND COALESCE(r.maker, ?2) = ?3 ORDER BY d.id",
            )?;
            let rows = query
                .query_map([&channel, &current.owner, &auth.device], |row| {
                    Ok(json!({
                        "device_id": row.get::<_, String>(0)?,
                        "name": row.get::<_, String>(1)?,
                        "stamp": row.get::<_, String>(5)?,
                        "signing_key": b64(&row.get::<_, Vec<u8>>(2)?),
                        "agreement_key": b64(&row.get::<_, Vec<u8>>(3)?),
                        "agreement_sig": b64(&row.get::<_, Vec<u8>>(4)?),
                    }))
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            Ok(rows)
        })
        .await?;
    Ok(Json(json!({ "requests": requests })))
}

/// `DELETE /v1/channels/{channel}/join-requests/{device}`: the owner declines, or an
/// admin declines a request made with one of their own invites.
pub async fn decline(
    State(state): State<AppState>,
    auth: Auth,
    Path((channel, device)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let asker = device.clone();
    let deleted = state
        .store
        .run(move |db| {
            let current = load_as_manager(db, &channel, &auth.device)?;
            Ok(db.execute(
                "DELETE FROM join_requests
                 WHERE channel = ?1 AND device = ?2 AND (?3 = ?4 OR COALESCE(maker, ?4) = ?3)",
                [&channel, &device, &auth.device, &current.owner],
            )?)
        })
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found());
    }
    state.wake(&asker, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct PutRoster {
    roster: Signed,
}

/// `PUT /v1/channels/{channel}/roster`: the owner or an admin publishes a new member
/// list. This, and a list sent along with a new channel record, are the only ways
/// members are added or removed.
///
/// Anyone new must have asked to join, so nobody is put in a channel unasked. Anyone
/// dropped stops receiving at once: what was still queued for them is wiped.
///
/// Someone in the last list may stay in this one whatever has become of them since:
/// whether to drop a member who has left, or whose device is gone, is for the owner and
/// the admins, not the server. Staying listed does not start delivery to them again.
pub async fn put_roster(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    Json(body): Json<PutRoster>,
) -> ApiResult<StatusCode> {
    let now = state.clock.now();
    let affected = state
        .store
        .run(move |db| {
            let tx = db.transaction()?;
            let affected = store_roster(&tx, &channel, &auth.device, &body.roster, now)?;
            tx.commit()?;
            store::checkpoint(db)?;
            Ok(affected)
        })
        .await?;
    state.wake_all(&affected, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}

/// Puts a new member list, signed and sent by `signer`, in force for `channel`, checked
/// against the channel's record as it stands in `tx`. Returns everyone it concerns.
/// Follow the commit with `store::checkpoint`: what was queued for anyone dropped is wiped.
fn store_roster(tx: &Connection, channel: &str, signer: &str, signed: &Signed, now: i64) -> ApiResult<Vec<String>> {
    let current = load_as_manager(tx, channel, signer)?;
    let key = store::signing_key(tx, signer)?.ok_or(ApiError::internal())?;
    let roster = open_roster(&current.record, &key, signed).map_err(|_| BAD_ROSTER)?;
    check_roster(&roster)?;
    if roster.version <= current.roster_version {
        return Err(ApiError::conflict("roster version must go up"));
    }

    let before: Vec<(String, bool)> = {
        let mut query = tx.prepare("SELECT device, gone FROM members WHERE channel = ?1")?;
        query.query_map([channel], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    // Who the roster being replaced lists.
    let last: String = tx.query_row("SELECT roster FROM channels WHERE id = ?1", [channel], |row| row.get(0))?;
    let last: Roster = serde_json::from_str(&last).map_err(|_| ApiError::internal())?;
    let was_listed: HashSet<&str> = last.members.iter().map(|member| member.device.as_str()).collect();
    let listed: HashSet<&str> = roster.members.iter().map(|member| member.device.as_str()).collect();

    // Everyone in the new list either was in the last one or has asked to join.
    let mut joining = Vec::new();
    for member in &roster.members {
        let asked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM join_requests WHERE channel = ?1 AND device = ?2)",
            [channel, member.device.as_str()],
            |row| row.get(0),
        )?;
        if asked {
            joining.push(member.device.as_str());
        } else if !was_listed.contains(member.device.as_str()) {
            return Err(ApiError::conflict("roster lists a device that has not asked to join"));
        }
    }
    let owner_key = owner_key(tx, &current.owner)?;
    let proof = store::Removal { owner_key: &owner_key, signer_key: &key, record: &current.signed, roster: signed };
    for (device, gone) in &before {
        if !listed.contains(device.as_str()) {
            store::drop_pending(tx, channel, device)?;
            tx.execute("DELETE FROM members WHERE channel = ?1 AND device = ?2", [channel, device.as_str()])?;
            // This roster is their proof that they were taken out. Someone who left
            // needs none: their phone gave the channel up when it did.
            if !gone {
                store::keep_removal(tx, channel, device, &proof, now)?;
            }
        }
    }
    // Delivery starts (or, for someone who left and has asked again, starts again) only
    // for those who asked. Anything they signed on leaving is spent.
    for device in joining {
        tx.execute(
            "INSERT INTO members (channel, device) VALUES (?1, ?2)
             ON CONFLICT (channel, device) DO UPDATE SET gone = 0",
            [channel, device],
        )?;
        tx.execute("DELETE FROM join_requests WHERE channel = ?1 AND device = ?2", [channel, device])?;
        tx.execute("DELETE FROM leaves WHERE channel = ?1 AND device = ?2", [channel, device])?;
        tx.execute("DELETE FROM removals WHERE channel = ?1 AND device = ?2", [channel, device])?;
    }
    // A leave has done its job once the list no longer has the member.
    let kept: Vec<String> = {
        let mut query = tx.prepare("SELECT device FROM leaves WHERE channel = ?1")?;
        query.query_map([channel], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for device in kept.iter().filter(|device| !listed.contains(device.as_str())) {
        tx.execute("DELETE FROM leaves WHERE channel = ?1 AND device = ?2", [channel, device.as_str()])?;
    }
    tx.execute(
        "UPDATE channels SET roster = ?2, roster_sig = ?3, roster_version = ?4, roster_key = ?5 WHERE id = ?1",
        params![channel, signed.record, signed.signature, roster.version as i64, key],
    )?;
    store::wipe_delivered(tx)?;

    let mut affected: Vec<String> = before.into_iter().map(|(device, _)| device).collect();
    affected.extend(roster.members.into_iter().map(|member| member.device));
    Ok(affected)
}

/// `GET /v1/channels/{channel}/members`: for members. The owner's signed channel record
/// and key; the signed roster and the key it was signed with (the owner's or an
/// admin's, which the record settles); who has left since it was signed; what those who
/// left signed to say so; and every listed device's keys (which each phone checks
/// against the device IDs in the roster).
///
/// The record and the roster come together, read in one step, because each is checked
/// against the other: a phone shown a new roster with an old record could find it signed
/// by someone the old record does not name.
///
/// `left` is only this server's word. `leaves` is each leaver's own, for phones to check.
pub async fn members(State(state): State<AppState>, auth: Auth, Path(channel): Path<String>) -> ApiResult<Json<Value>> {
    state
        .store
        .run(move |db| {
            if !store::is_member(db, &channel, &auth.device)? {
                return Err(ApiError::not_found());
            }
            let current = load(db, &channel)?;
            let owner_key = owner_key(db, &current.owner)?;
            let (roster, roster_sig, roster_key): (String, String, Option<Vec<u8>>) =
                db.query_row("SELECT roster, roster_sig, roster_key FROM channels WHERE id = ?1", [&channel], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            let mut query = db.prepare(
                "SELECT d.id, m.gone, d.signing_key, d.agreement_key, d.agreement_sig, k.record, k.signature
                 FROM members m JOIN devices d ON d.id = m.device
                 LEFT JOIN messaging_keys k ON k.device = d.id
                 WHERE m.channel = ?1 ORDER BY d.id",
            )?;
            let mut gone = Vec::new();
            let mut keys = Vec::new();
            let mut rows = query.query([&channel])?;
            while let Some(row) = rows.next()? {
                let device: String = row.get(0)?;
                if row.get::<_, bool>(1)? {
                    gone.push(device.clone());
                }
                let messaging = match (row.get::<_, Option<String>>(5)?, row.get::<_, Option<String>>(6)?) {
                    (Some(record), Some(signature)) => json!({ "record": record, "signature": signature }),
                    _ => Value::Null,
                };
                keys.push(json!({
                    "device_id": device,
                    "signing_key": b64(&row.get::<_, Vec<u8>>(2)?),
                    "agreement_key": b64(&row.get::<_, Vec<u8>>(3)?),
                    "agreement_sig": b64(&row.get::<_, Vec<u8>>(4)?),
                    "messaging_keys": messaging,
                }));
            }
            drop(rows);
            let mut query = db.prepare(
                "SELECT device, signing_key, record, signature FROM leaves WHERE channel = ?1 ORDER BY device",
            )?;
            let leaves = query
                .query_map([&channel], |row| {
                    Ok(json!({
                        "device_id": row.get::<_, String>(0)?,
                        "signing_key": b64(&row.get::<_, Vec<u8>>(1)?),
                        "leave": { "record": row.get::<_, String>(2)?, "signature": row.get::<_, String>(3)? },
                    }))
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()?;
            Ok(Json(json!({
                "channel": current.signed,
                "owner_key": b64(&owner_key),
                "roster": { "record": roster, "signature": roster_sig },
                "roster_key": b64(roster_key.as_deref().unwrap_or(&owner_key)),
                "left": gone,
                "leaves": leaves,
                "keys": keys,
            })))
        })
        .await
}

#[derive(Deserialize)]
pub struct Leaving {
    leave: Signed,
}

/// `DELETE /v1/channels/{channel}/members/me`: leave. Delivery to the leaver stops now.
///
/// The body is `{"leave": ...}`, the leaver's signed [`deaddrop_core::records::Leave`].
/// The owner's phone, or an admin's, checks it and then signs a roster without them (an
/// admin who leaves waits for the owner's: nobody else can take an admin off the list).
/// Versions up to 0.1.1 send no body: their leaving is then only this server's word, and
/// it is for the channel's owner and admins to decide whether to drop them.
pub async fn leave(
    State(state): State<AppState>,
    auth: Auth,
    Path(channel): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    const BAD_LEAVE: ApiError = ApiError::bad("leave is not valid or not signed by this device");
    let leaving: Option<Leaving> =
        if body.is_empty() { None } else { Some(serde_json::from_slice(&body).map_err(|_| BAD_LEAVE)?) };
    let remaining = state
        .store
        .run(move |db| {
            let current = load(db, &channel)?;
            if !store::is_member(db, &channel, &auth.device)? {
                return Err(ApiError::not_found());
            }
            if current.owner == auth.device {
                return Err(ApiError::conflict("the owner cannot leave; delete the channel instead"));
            }
            let tx = db.transaction()?;
            if let Some(leaving) = &leaving {
                let key = store::signing_key(&tx, &auth.device)?.ok_or(ApiError::internal())?;
                if !store::keep_leave(&tx, &channel, &auth.device, &key, &leaving.leave)? {
                    return Err(BAD_LEAVE);
                }
            }
            tx.execute("UPDATE members SET gone = 1 WHERE channel = ?1 AND device = ?2", [&channel, &auth.device])?;
            store::drop_pending(&tx, &channel, &auth.device)?;
            store::wipe_delivered(&tx)?;
            tx.commit()?;
            store::checkpoint(db)?;
            Ok(store::member_devices(db, &channel)?)
        })
        .await?;
    state.wake_all(&remaining, Wake::Changed);
    Ok(StatusCode::NO_CONTENT)
}
