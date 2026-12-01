//! Who may do what: the people who run a server (its operators, and the server admins
//! they appoint), and the people who run a channel (its owner, and the admins the owner
//! names).

mod common;

use axum::http::StatusCode;
use common::*;
use deaddrop_core::encoding::{b64, unb64};
use deaddrop_core::records::{ChannelRecord, Roster, Signed, open_removal, open_roster};
use deaddrop_core::soft::SoftDevice;
use deaddropd::{AppState, Store};
use serde_json::json;

/// Makes `phone` a server admin, or takes that away, as the operator.
async fn appoint(server: &Server, phone: &Phone, admin: bool) -> StatusCode {
    let path = format!("/v1/operator/devices/{}/admin", phone.id);
    server.as_phone(&server.operator, PUT, &path, Some(json!({ "admin": admin }))).await.0
}

/// What the server tells a phone it is.
async fn me(server: &Server, phone: &Phone) -> serde_json::Value {
    let (status, mine) = server.as_phone(phone, GET, "/v1/channels", None).await;
    assert_eq!(status, StatusCode::OK);
    mine["me"].clone()
}

async fn try_channel(server: &Server, owner: &Phone) -> StatusCode {
    let id = deaddrop_core::encoding::random_id();
    let body = json!({
        "channel": owner.device.seal(&channel_record(owner, &id, 3600, 1)),
        "roster": owner.device.seal(&roster_by(owner, &id, 1, &[(owner, "Owner")])),
    });
    server.as_phone(owner, POST, "/v1/channels", Some(body)).await.0
}

#[tokio::test]
async fn only_the_people_who_run_a_server_create_channels_unless_it_says_anyone_may() {
    let server = Server::installed().await;
    let (helper, other) = (server.phone().await, server.phone().await);

    assert_eq!(try_channel(&server, &server.operator).await, StatusCode::CREATED);
    assert_eq!(try_channel(&server, &helper).await, StatusCode::FORBIDDEN);
    assert_eq!(me(&server, &helper).await, json!({ "operator": false, "admin": false, "may_create": false }));
    assert_eq!(me(&server, &server.operator).await, json!({ "operator": true, "admin": false, "may_create": true }));

    // The operator makes one of them a server admin. Nobody else can.
    let path = format!("/v1/operator/devices/{}/admin", helper.id);
    let (status, _) = server.as_phone(&other, PUT, &path, Some(json!({ "admin": true }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(appoint(&server, &helper, true).await, StatusCode::NO_CONTENT);
    assert_eq!(me(&server, &helper).await, json!({ "operator": false, "admin": true, "may_create": true }));
    assert_eq!(try_channel(&server, &helper).await, StatusCode::CREATED);
    assert_eq!(try_channel(&server, &other).await, StatusCode::FORBIDDEN);

    // It can be taken away again.
    assert_eq!(appoint(&server, &helper, false).await, StatusCode::NO_CONTENT);
    assert_eq!(try_channel(&server, &helper).await, StatusCode::FORBIDDEN);

    // Or the operator says anyone may. The other settings stay as they were.
    server.let_anyone_create().await;
    assert_eq!(try_channel(&server, &other).await, StatusCode::CREATED);
    assert_eq!(me(&server, &other).await["may_create"], json!(true));
    let ways = json!({ "open": true, "tokens": true, "approval": false });
    let (_, settings) = server.as_phone(&server.operator, PUT, "/v1/operator/settings", Some(ways)).await;
    assert_eq!(settings["anyone_creates"], json!(true), "left alone when it is not mentioned");
}

#[tokio::test]
async fn a_server_admin_helps_run_the_server_but_not_the_people_who_run_it() {
    let server = Server::installed().await;
    let (helper, second, ordinary) = (server.phone().await, server.phone().await, server.phone().await);
    assert_eq!(appoint(&server, &helper, true).await, StatusCode::NO_CONTENT);
    assert_eq!(appoint(&server, &second, true).await, StatusCode::NO_CONTENT);

    // Invites, the list of devices, approving and removing are a server admin's too.
    let (status, _) = server.as_phone(&helper, POST, "/v1/operator/invites", Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, listed) = server.as_phone(&helper, GET, "/v1/operator/devices", None).await;
    assert_eq!(status, StatusCode::OK);
    let entry = |id: &str| listed["devices"].as_array().unwrap().iter().find(|d| d["device_id"] == id).cloned();
    assert_eq!(entry(&helper.id).unwrap()["admin"], json!(true));
    assert_eq!(entry(&ordinary.id).unwrap()["admin"], json!(false));
    let approve = format!("/v1/operator/devices/{}/approve", ordinary.id);
    assert_eq!(server.as_phone(&helper, POST, &approve, None).await.0, StatusCode::NO_CONTENT);

    // The settings, the password and who the server admins are stay the operator's.
    let ways = json!({ "open": true, "tokens": true, "approval": false });
    for (method, path, body) in [
        (GET, "/v1/operator/settings".to_owned(), None),
        (PUT, "/v1/operator/settings".to_owned(), Some(ways)),
        (PUT, "/v1/operator/password".to_owned(), Some(json!({ "password": "x" }))),
        (PUT, format!("/v1/operator/devices/{}/admin", ordinary.id), Some(json!({ "admin": true }))),
        // Nor can a server admin remove an operator or another server admin.
        (DELETE, format!("/v1/operator/devices/{}", server.operator.id), None),
        (DELETE, format!("/v1/operator/devices/{}", second.id), None),
    ] {
        let (status, _) = server.as_phone(&helper, method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    let remove = |phone: &Phone| format!("/v1/operator/devices/{}", phone.id);
    assert_eq!(server.as_phone(&helper, DELETE, &remove(&ordinary), None).await.0, StatusCode::NO_CONTENT);
    // The operator can remove a server admin.
    assert_eq!(server.as_phone(&server.operator, DELETE, &remove(&second), None).await.0, StatusCode::NO_CONTENT);
    // Someone not on the server is not made anything.
    assert_eq!(appoint(&server, &second, true).await, StatusCode::NOT_FOUND);
}

/// A channel owned by `owner` in which `admin` has been made an admin (record version 2,
/// roster version 2), with `member` an ordinary member.
async fn channel_with_admin(server: &Server, owner: &Phone, admin: &Phone, member: &Phone) -> String {
    let channel = server.channel_with(owner, 3600, &[(admin, "Admin"), (member, "Member")]).await;
    assert_eq!(server.put_record(owner, &channel, 2, &[admin], None).await.0, StatusCode::NO_CONTENT);
    channel
}

/// Asks to join with an invite made by `inviter`; returns the invite's token.
async fn ask_with_invite_from(server: &Server, inviter: &Phone, channel: &str, asker: &Phone) -> (StatusCode, String) {
    let (status, reply) =
        server.as_phone(inviter, POST, &format!("/v1/channels/{channel}/invites"), Some(json!({ "uses": 2 }))).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let token = reply["token"].as_str().unwrap().to_owned();
    (ask_with(server, channel, asker, &token).await, token)
}

async fn ask_with(server: &Server, channel: &str, asker: &Phone, token: &str) -> StatusCode {
    let body = json!({ "token": token, "name": "Newcomer", "stamp": "stamp" });
    server.as_phone(asker, POST, &format!("/v1/channels/{channel}/join-requests"), Some(body)).await.0
}

async fn asking(server: &Server, phone: &Phone, channel: &str) -> Result<usize, StatusCode> {
    let (status, reply) = server.as_phone(phone, GET, &format!("/v1/channels/{channel}/join-requests"), None).await;
    if status == StatusCode::OK { Ok(reply["requests"].as_array().unwrap().len()) } else { Err(status) }
}

#[tokio::test]
async fn an_admin_the_owner_names_lets_people_in_and_takes_them_out() {
    let server = Server::new().await;
    let (owner, admin, member, newcomer) =
        (server.phone().await, server.phone().await, server.phone().await, server.phone().await);
    let channel = server.channel_with(&owner, 3600, &[(&admin, "Admin"), (&member, "Member")]).await;
    let all = [(&owner, "Owner"), (&admin, "Admin"), (&member, "Member")];

    // Until the owner says so, a member's signature on a member list counts for nothing.
    assert_eq!(
        server.put_roster(&admin, &channel, &roster_by(&admin, &channel, 3, &all)).await.0,
        StatusCode::FORBIDDEN
    );
    let invites = format!("/v1/channels/{channel}/invites");
    assert_eq!(server.as_phone(&admin, POST, &invites, Some(json!({}))).await.0, StatusCode::FORBIDDEN);
    // Nobody but the owner can name an admin, and only a member can be one.
    let mut record = channel_record(&owner, &channel, 3600, 2);
    record.admins = vec![admin.id.clone()];
    let path = format!("/v1/channels/{channel}");
    let forged = json!({ "channel": admin.device.seal(&record) });
    assert_eq!(server.as_phone(&admin, PUT, &path, Some(forged)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(server.put_record(&owner, &channel, 2, &[&newcomer], None).await.0, StatusCode::CONFLICT);
    assert_eq!(server.put_record(&owner, &channel, 2, &[&owner], None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(server.put_record(&owner, &channel, 2, &[&admin], None).await.0, StatusCode::NO_CONTENT);

    // The admin invites someone. The request is the admin's to answer: the stamp on it
    // was made with the admin's invite, which only the admin's phone can check.
    let (status, _) = ask_with_invite_from(&server, &admin, &channel, &newcomer).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(asking(&server, &admin, &channel).await, Ok(1));
    assert_eq!(asking(&server, &owner, &channel).await, Ok(0));
    assert_eq!(asking(&server, &member, &channel).await, Err(StatusCode::FORBIDDEN));

    // The admin signs the newcomer in. The list must say who signed it, and be signed by them.
    let grown = [(&owner, "Owner"), (&admin, "Admin"), (&member, "Member"), (&newcomer, "Newcomer")];
    let claims_owner = roster_by(&owner, &channel, 3, &grown);
    assert_eq!(server.put_roster(&admin, &channel, &claims_owner).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(server.put_roster(&admin, &channel, &roster(&channel, 3, &grown)).await.0, StatusCode::BAD_REQUEST);
    let signed_in = roster_by(&admin, &channel, 3, &grown);
    assert_eq!(server.put_roster(&admin, &channel, &signed_in).await.0, StatusCode::NO_CONTENT);

    // Every member is given the record, the list, and the key the list was signed with,
    // which is all a phone needs to check it.
    let (status, view) = server.as_phone(&newcomer, GET, &format!("/v1/channels/{channel}/members"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["roster_key"], json!(b64(&admin.device.signing_key_der())));
    let owner_key = unb64(view["owner_key"].as_str().unwrap()).unwrap();
    let record: Signed = serde_json::from_value(view["channel"].clone()).unwrap();
    let record: ChannelRecord = record.open(&owner_key).unwrap();
    let list: Signed = serde_json::from_value(view["roster"].clone()).unwrap();
    assert_eq!(open_roster(&record, &admin.device.signing_key_der(), &list), Ok(signed_in));
    assert!(open_roster(&record, &member.device.signing_key_der(), &list).is_err());

    // An admin cannot sign the owner out, and stays out of the owner's business.
    let no_owner = roster_by(&admin, &channel, 4, &[(&admin, "Admin"), (&member, "Member")]);
    assert_eq!(server.put_roster(&admin, &channel, &no_owner).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(server.as_phone(&admin, DELETE, &path, None).await.0, StatusCode::FORBIDDEN);

    // An admin takes a member out. What the member is shown as proof is the admin's
    // list, with the admin's key and the owner's record naming the admin.
    let shrunk = roster_by(&admin, &channel, 4, &[(&owner, "Owner"), (&admin, "Admin"), (&newcomer, "Newcomer")]);
    assert_eq!(server.put_roster(&admin, &channel, &shrunk).await.0, StatusCode::NO_CONTENT);
    let (_, mine) = server.as_phone(&member, GET, "/v1/channels", None).await;
    let proof = &mine["removed"][0];
    let key = unb64(proof["owner_key"].as_str().unwrap()).unwrap();
    let record: Signed = serde_json::from_value(proof["channel"].clone()).unwrap();
    let record: ChannelRecord = record.open(&key).unwrap();
    let signer = unb64(proof["roster_key"].as_str().unwrap()).unwrap();
    let list: Signed = serde_json::from_value(proof["roster"].clone()).unwrap();
    assert_eq!(open_removal(&record, &member.id, 3, &signer, &list), Ok(shrunk));
    // Under a record that does not name the admin, the same list proves nothing.
    let unnamed = ChannelRecord { admins: Vec::new(), ..record };
    assert!(open_removal(&unnamed, &member.id, 3, &signer, &list).is_err());
}

#[tokio::test]
async fn an_admin_is_taken_out_only_by_the_owner_and_their_list_and_invites_go_with_them() {
    let server = Server::new().await;
    let (owner, admin, member, newcomer) =
        (server.phone().await, server.phone().await, server.phone().await, server.phone().await);
    let channel = channel_with_admin(&server, &owner, &admin, &member).await;
    let all = [(&owner, "Owner"), (&admin, "Admin"), (&member, "Member")];

    // Two people are asking: one with the admin's invite, one with the owner's.
    let (status, admins_token) = ask_with_invite_from(&server, &admin, &channel, &newcomer).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let other = server.phone().await;
    assert_eq!(ask_with_invite_from(&server, &owner, &channel, &other).await.0, StatusCode::ACCEPTED);
    // The admin signs the list in force.
    assert_eq!(
        server.put_roster(&admin, &channel, &roster_by(&admin, &channel, 3, &all)).await.0,
        StatusCode::NO_CONTENT
    );

    // The owner cannot leave an admin's list standing with that admin no longer named,
    // nor take an admin off the list while still naming them.
    assert_eq!(server.put_record(&owner, &channel, 3, &[], None).await.0, StatusCode::CONFLICT);
    let without = roster_by(&owner, &channel, 4, &[(&owner, "Owner"), (&member, "Member")]);
    assert_eq!(server.put_roster(&owner, &channel, &without).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(server.put_record(&owner, &channel, 3, &[&admin], Some(&without)).await.0, StatusCode::BAD_REQUEST);
    let (_, mine) = server.as_phone(&owner, GET, "/v1/channels", None).await;
    assert_eq!((&mine["channels"][0]["version"], &mine["channels"][0]["roster_version"]), (&json!(2), &json!(3)));

    // The record and the list change together.
    assert_eq!(server.put_record(&owner, &channel, 3, &[], Some(&without)).await.0, StatusCode::NO_CONTENT);
    let (_, view) = server.as_phone(&member, GET, &format!("/v1/channels/{channel}/members"), None).await;
    assert_eq!(view["roster_key"], view["owner_key"]);
    let list: Roster = serde_json::from_str(view["roster"]["record"].as_str().unwrap()).unwrap();
    assert_eq!(list, without);

    // The former admin is out, signs nothing, and their invite lets nobody ask. Whoever
    // was asking with it is asking no longer; the owner's own invite is not touched.
    assert_eq!(
        server.put_roster(&admin, &channel, &roster_by(&admin, &channel, 5, &all)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(ask_with(&server, &channel, &server.phone().await, &admins_token).await, StatusCode::FORBIDDEN);
    assert_eq!(asking(&server, &owner, &channel).await, Ok(1));
    assert_eq!(server.rows("join_requests").await, 1);
    let (_, mine) = server.as_phone(&newcomer, GET, "/v1/channels", None).await;
    assert_eq!(mine["requests"], json!([]));
}

#[tokio::test]
async fn an_admin_who_leaves_is_one_no_longer() {
    let server = Server::new().await;
    let (owner, admin, member) = (server.phone().await, server.phone().await, server.phone().await);
    let channel = channel_with_admin(&server, &owner, &admin, &member).await;
    let path = format!("/v1/channels/{channel}/members/me");
    assert_eq!(server.as_phone(&admin, DELETE, &path, None).await.0, StatusCode::NO_CONTENT);
    let all = [(&owner, "Owner"), (&admin, "Admin"), (&member, "Member")];
    assert_eq!(
        server.put_roster(&admin, &channel, &roster_by(&admin, &channel, 3, &all)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(asking(&server, &admin, &channel).await, Err(StatusCode::FORBIDDEN));
}

#[tokio::test]
async fn a_database_from_before_admins_is_brought_up_to_date() {
    let directory = std::env::temp_dir().join(format!("deaddrop-admins-test-{}", deaddrop_core::encoding::random_id()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("deaddrop.db");
    {
        // The tables as version 0.1.1 made them, with a device and a channel in them.
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE devices (id TEXT PRIMARY KEY, signing_key BLOB NOT NULL, agreement_key BLOB NOT NULL,
                agreement_sig BLOB NOT NULL, status TEXT NOT NULL, operator INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
             CREATE TABLE tokens (hash BLOB PRIMARY KEY, scope TEXT NOT NULL, uses_left INTEGER NOT NULL,
                expires INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE channels (id TEXT PRIMARY KEY, owner TEXT NOT NULL, record TEXT NOT NULL,
                signature TEXT NOT NULL, version INTEGER NOT NULL, max_age INTEGER NOT NULL, roster TEXT NOT NULL,
                roster_sig TEXT NOT NULL, roster_version INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE removals (channel TEXT NOT NULL, device TEXT NOT NULL, owner_key BLOB NOT NULL,
                closed INTEGER NOT NULL, record TEXT NOT NULL, signature TEXT NOT NULL, expires INTEGER NOT NULL,
                PRIMARY KEY (channel, device)) WITHOUT ROWID;
             CREATE TABLE join_requests (channel TEXT NOT NULL, device TEXT NOT NULL, name TEXT NOT NULL,
                PRIMARY KEY (channel, device)) WITHOUT ROWID;
             INSERT INTO devices VALUES ('aaaaaaaaaaaaaaaa', x'01', x'02', x'03', 'active', 1);",
        )
        .unwrap();
    }
    let (state, _) = AppState::open(Store::open(&path).unwrap()).await.unwrap();
    let found: (bool, i64) = state
        .store
        .run(|db| {
            let admin = db.query_row("SELECT admin FROM devices", [], |row| row.get(0))?;
            let columns = db.query_row(
                "SELECT count(*) FROM pragma_table_info('removals') WHERE name IN ('signer_key', 'channel_record', 'channel_sig')",
                [],
                |row| row.get(0),
            )?;
            db.execute_batch("SELECT maker FROM tokens; SELECT maker, stamp FROM join_requests; SELECT roster_key FROM channels;")?;
            Ok((admin, columns))
        })
        .await
        .unwrap();
    assert_eq!(found, (false, 3));
    drop(state);
    let _ = std::fs::remove_dir_all(&directory);
}

/// A new operator token, as `deaddropd operator-token` makes on the machine.
async fn operator_token(server: &Server) -> String {
    server.state.store.run(|db| Ok(deaddropd::state::new_operator_token(db)?)).await.unwrap()
}

async fn claim(server: &Server, phone: &Phone, token: &str) -> (StatusCode, serde_json::Value) {
    server.as_phone(phone, POST, "/v1/operator/claim", Some(json!({ "token": token }))).await
}

#[tokio::test]
async fn a_device_already_on_the_server_becomes_an_operator_with_a_token_from_the_machine() {
    let server = Server::new().await;
    let (second, other) = (server.phone().await, server.phone().await);
    let channel = server.channel(&second, 3600).await;
    assert_eq!(appoint(&server, &second, true).await, StatusCode::NO_CONTENT);

    // Nothing but an operator token does it. An invite to the server is refused, and is
    // still good for whoever it was meant for.
    let invite = server.invite(1, 3600).await;
    assert_eq!(claim(&server, &second, &invite).await.0, StatusCode::FORBIDDEN);
    assert_eq!(claim(&server, &second, "abcdefghijklmnopqrstuvwxyz234567").await.0, StatusCode::FORBIDDEN);
    assert_eq!(me(&server, &second).await["operator"], json!(false));
    assert_eq!(server.register(&SoftDevice::new(), json!({ "token": invite })).await.0, StatusCode::CREATED);

    let token = operator_token(&server).await;
    // It takes a signed-in device.
    let (status, _) = server.anon(POST, "/v1/operator/claim", Some(json!({ "token": token }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A device that is an operator already is told so, and the token is not spent on it.
    assert_eq!(claim(&server, &server.operator, &token).await.0, StatusCode::OK);

    let operator = json!({ "operator": true, "admin": false, "may_create": true });
    assert_eq!(claim(&server, &second, &token).await, (StatusCode::OK, operator.clone()));
    assert_eq!(me(&server, &second).await, operator);
    // It is the device it was, signed in as before and with the channel it owns.
    let (status, shown) = server.as_phone(&second, GET, &format!("/v1/channels/{channel}"), None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    // And it does what only an operator does.
    assert_eq!(server.as_phone(&second, GET, "/v1/operator/settings", None).await.0, StatusCode::OK);
    let path = format!("/v1/operator/devices/{}/admin", other.id);
    let (status, _) = server.as_phone(&second, PUT, &path, Some(json!({ "admin": true }))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, listed) = server.as_phone(&server.operator, GET, "/v1/operator/devices", None).await;
    let entry = listed["devices"].as_array().unwrap().iter().find(|d| d["device_id"] == second.id.as_str()).unwrap();
    assert_eq!((&entry["operator"], &entry["admin"]), (&json!(true), &json!(false)), "one or the other");

    // The token worked once.
    assert_eq!(claim(&server, &other, &token).await.0, StatusCode::FORBIDDEN);
    assert_eq!(server.register(&SoftDevice::new(), json!({ "token": token })).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_operator_token_lets_in_a_device_that_was_waiting_for_approval() {
    let server = Server::installed().await;
    let ways = json!({ "open": false, "tokens": true, "approval": true });
    assert_eq!(server.as_phone(&server.operator, PUT, "/v1/operator/settings", Some(ways)).await.0, StatusCode::OK);
    let device = SoftDevice::new();
    let invite = server.invite(1, 3600).await;
    let (status, reply) = server.register(&device, json!({ "token": invite })).await;
    assert_eq!((status, &reply["status"]), (StatusCode::CREATED, &json!("pending")));
    let session = server.sign_in(&device).await.unwrap();
    let waiting = Phone { id: device.device_id(), device, token: session };
    assert_eq!(server.as_phone(&waiting, GET, "/v1/channels", None).await.0, StatusCode::FORBIDDEN);

    // Waiting gives it nothing here but the chance to present the right token.
    assert_eq!(claim(&server, &waiting, "abcdefghijklmnopqrstuvwxyz234567").await.0, StatusCode::FORBIDDEN);
    assert_eq!(server.as_phone(&waiting, GET, "/v1/channels", None).await.0, StatusCode::FORBIDDEN);
    let token = operator_token(&server).await;
    assert_eq!(claim(&server, &waiting, &token).await.0, StatusCode::OK);
    assert_eq!(me(&server, &waiting).await["operator"], json!(true));
}
