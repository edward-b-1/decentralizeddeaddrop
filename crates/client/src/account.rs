//! One identity on one server.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use deaddrop_core::encoding::{b64, is_base32, random_id, random_token, unb64};
use deaddrop_core::keys;
use deaddrop_core::records::{
    ChannelRecord, Closed, Leave, Roster, RosterMember, Signed, SignedKey, open_closed, open_leave,
    open_messaging_keys, open_removal, open_roster,
};
use deaddrop_crypto::{Error as CryptoError, Incoming, Messenger};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::Api;
use crate::link::{ChannelInvite, Link, ServerAddress};
use crate::live::Live;
use crate::{ClientError, DeviceKeys, key_b64};

/// Prekeys the server should hold for this device, and when to top them up.
const PREKEY_TARGET: usize = 50;
const PREKEY_LOW: u64 = 25;
/// How old a fallback prekey gets before this device replaces it, at its next sync. The
/// one it replaces is kept until the replacement after that, so that a session somebody
/// started with it just before the change still opens, and is then destroyed. On a
/// device that syncs daily, a fallback prekey's private half lives about two of these.
const FALLBACK_LIFETIME_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Called with the account's whole state whenever it must be stored before the engine
/// goes on. The bytes are secret key material: encrypt them before they touch a disk.
pub type Save<'a> = &'a mut dyn FnMut(&[u8]);

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// How a new device gets onto a server.
#[derive(Default, Clone, Debug)]
pub struct WayIn {
    pub token: Option<String>,
    pub password: Option<String>,
}

/// Which ways onto a server are switched on (docs/PROTOCOL.md section 3), and who may
/// create channels on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaysIn {
    pub open: bool,
    pub tokens: bool,
    pub approval: bool,
    /// Whether a server password is set.
    pub password: bool,
    /// Whether any device may create channels, and not only the operators and the server
    /// admins. Read here, and set with [`Account::set_anyone_creates`].
    pub anyone_creates: bool,
}

/// A channel as this device knows it. Everything here has been checked against the
/// owner's signature, or against an admin's whom the owner's signature names. If the
/// server's latest account of the channel failed a check (`trouble`), this is the
/// channel as it stood when it last passed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub name: String,
    /// Device ID of the owner.
    pub owner: String,
    /// Maximum message age, in seconds.
    pub max_age: u64,
    pub record_version: u64,
    pub roster_version: u64,
    /// The members the owner has made admins: with the owner, the only ones whose
    /// signature on the member list counts.
    #[serde(default)]
    pub admins: Vec<String>,
    /// Everyone in the signed roster.
    pub members: Vec<RosterMember>,
    /// Members no longer taking part, though the roster still lists them: everyone in
    /// `confirmed` and `missing`, and anyone the server says has left. Nothing is sent
    /// to them. Apart from `confirmed`, this is only the server's word, so it is
    /// something to show and never a reason to sign anyone out.
    pub left: Vec<String>,
    /// Those who have left by their own signed word, which this device has checked.
    /// The owner's phone signs a roster without them the next time it is in touch.
    #[serde(default)]
    pub confirmed: Vec<String>,
    /// Those whose device the server no longer has (they took the server off their
    /// phone, or its operator removed them, or the server is hiding them).
    #[serde(default)]
    pub missing: Vec<String>,
    /// The server no longer shows this device the channel, and has shown nothing signed
    /// by the owner to say why (a roster without this device, or the owner's word that
    /// the channel is deleted). That is only the server's word, so the channel and its
    /// keys are kept, for the person holding the phone to remove or not. Nothing can be
    /// sent or received meanwhile. If the server shows the channel again, it carries on.
    #[serde(default)]
    pub unlisted: bool,
    /// Members whose messaging keys, as the server gives them, do not check out: they
    /// are not the keys this device first saw for that member, or are not signed by
    /// that member's device, or cannot be read. Nothing is sent to them, and nothing
    /// they send can be opened. The rest of the channel carries on.
    #[serde(default)]
    pub distrusted: Vec<String>,
    /// Why the server's latest account of this channel was not believed, the last time
    /// this device looked: a member list not signed by the owner, say, or an older one
    /// than it has seen. Everything else here is then what was last verified, and is
    /// what goes on being used. `None` once the channel passes its checks again.
    #[serde(default)]
    pub trouble: Option<String>,
}

impl Channel {
    pub fn name_of(&self, device: &str) -> Option<&str> {
        self.members.iter().find(|member| member.device == device).map(|member| member.name.as_str())
    }

    /// Whether `device` may let people in and take them out: the owner or an admin.
    pub fn manages(&self, device: &str) -> bool {
        device == self.owner || self.admins.iter().any(|admin| admin == device)
    }
}

/// A device registered on a server, as the people who run it see it: an ID, and whether
/// it is one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerDevice {
    pub device: String,
    /// Registered but not yet approved.
    pub waiting: bool,
    pub operator: bool,
    /// A server admin: appointed by an operator to help run the server.
    pub admin: bool,
}

/// How long to wait before asking the same member for the same channel's keys again.
const ASK_AGAIN_SECONDS: i64 = 60;

/// Someone asking to join a channel this account owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinRequest {
    pub device: String,
    pub name: String,
}

/// Something [`Account::sync`] has to tell the app.
///
/// A message, readable or not, carries an `id`: a random identifier this device gives
/// it when it opens it. The engine keeps every message it has opened and goes on
/// handing it over, under the same ID, until [`Account::stored`] says the app has it.
/// An app that keeps the ID with each message it stores never shows a message twice.
///
/// The ID is random, not a count, so that it depends on nothing the engine remembers:
/// an ID can never be given to a second message, whatever becomes of the saved state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Message {
        id: String,
        channel: String,
        /// Device ID of the sender, as proved by the encryption (not the server's word).
        sender: String,
        /// The sender's name in this channel, from the owner's roster.
        sender_name: Option<String>,
        text: String,
        /// When the sender says they sent it, Unix seconds.
        sent: i64,
    },
    /// A message arrived that cannot be opened, for example because its keys expired
    /// from the queue before this device collected them.
    Unreadable { id: String, channel: String, sender: String },
    /// The list of channels, or something about one of them, has changed.
    ChannelsChanged,
}

/// An invite this device made to a channel it owns or is an admin of: the secret a
/// request to join must be stamped with. Kept until it has let in as many devices as it was made for, or
/// until it has run out with nobody still asking under it.
#[derive(Clone, Serialize, Deserialize)]
struct Invite {
    channel: String,
    secret: String,
    /// When the server stops taking its token, Unix seconds.
    expires: i64,
    uses_left: u32,
    /// Devices let in with it. A stamp is not taken twice from the same device, so a
    /// request that was answered cannot be shown again later.
    admitted: Vec<String>,
}

/// A channel this device has asked to join. The owner's ID comes from the invite, and
/// is what the channel is checked against once the owner lets the device in.
#[derive(Clone, Serialize, Deserialize)]
struct Asked {
    channel: String,
    owner: String,
    /// Why the channel was not believed when the owner let this device in, if it was
    /// not. It is then not taken up, and is looked at again with each sync.
    #[serde(default)]
    trouble: Option<String>,
}

/// Why a message did not go, and never will.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Why {
    /// This device is no longer in the channel, or the channel is gone.
    NotInChannel,
    /// The message is too large to send.
    TooLarge,
    /// Anything else, in the engine's own words or the server's.
    Other(String),
}

/// A message [`Account::send`] took that the server will never take. Kept, and listed by
/// [`Account::not_sent`], until [`Account::stored`] says the app has made a note of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotSent {
    /// The ID [`Account::send`] gave the message.
    pub id: String,
    pub channel: String,
    pub why: Why,
}

/// A message taken from the app and not yet sealed. It is sealed when its turn comes to
/// go, which may need the server (for the keys of a member not yet written to).
#[derive(Clone, Serialize, Deserialize)]
struct Draft {
    id: String,
    channel: String,
    /// What is to be sealed.
    payload: String,
}

/// Something sealed and waiting to be posted. Kept in the saved state so that nothing
/// encrypted is ever lost between being made and being sent.
#[derive(Clone, Serialize, Deserialize)]
struct Outgoing {
    channel: String,
    /// One member (a key hand-over) or everyone (a message).
    to: Option<String>,
    body: String,
    /// The ID [`Account::send`] gave it, if it is a message the app sent. Absent from
    /// state saved by versions up to 0.1.1.
    #[serde(default)]
    id: Option<String>,
}

/// Whether something that failed can never succeed if it is simply tried again, and if
/// so why. `None` means it may yet: the server could not be reached, or is in trouble,
/// or has for the moment stopped taking this device's requests.
///
/// Sending goes by this to tell a message that must wait from one that will never go.
/// So does bringing channels up to date, to tell a server that is out of reach (stop,
/// and try it all again later) from one channel that does not check out (leave that
/// channel as it was, and go on to the rest).
fn never(error: &ClientError) -> Option<Why> {
    match error {
        ClientError::Unreachable | ClientError::AwaitingApproval => None,
        // A request the server has understood and turned down gets the same answer
        // however often it is made. Not so one it had no session for (401, 403), one it
        // gave up waiting for (408), or one too many (429); nor any fault of its own.
        ClientError::Refused { status, message } => match status {
            401 | 403 | 408 | 429 => None,
            404 => Some(Why::NotInChannel),
            413 => Some(Why::TooLarge),
            400..=499 => Some(Why::Other(format!("the server refused it: {message}"))),
            _ => None,
        },
        ClientError::UnknownChannel
        | ClientError::Crypto(deaddrop_crypto::Error::NotAMember | deaddrop_crypto::Error::UnknownChannel) => {
            Some(Why::NotInChannel)
        }
        ClientError::Crypto(deaddrop_crypto::Error::TooLarge) => Some(Why::TooLarge),
        other => Some(Why::Other(other.to_string())),
    }
}

/// A message this device has opened and the app has not yet said it has stored. Kept
/// in the saved state beside the keys that opened it: opening a message destroys the
/// key for it and the server wipes its copy, so from then on this is the only one.
#[derive(Clone, Serialize, Deserialize)]
struct Kept {
    /// The server's ID for the queued message this came from.
    queued: String,
    event: Event,
}

struct Session {
    token: String,
    expires: i64,
}

pub struct Account {
    address: ServerAddress,
    api: Api,
    device: String,
    server_id: String,
    operator: bool,
    /// A server admin, by an operator's appointment. Like `operator` and `may_create`,
    /// this is the server's word, asked for again with every sync.
    admin: bool,
    may_create: bool,
    keys_published: bool,
    session: Option<Session>,
    messenger: Messenger,
    channels: BTreeMap<String, Channel>,
    asked: Vec<Asked>,
    /// Invites made to channels this device owns, and not yet used up.
    invites: Vec<Invite>,
    /// Messages the app has sent that are not yet sealed, oldest first.
    drafts: VecDeque<Draft>,
    /// What is sealed and not yet taken by the server, oldest first. All of it goes
    /// before the next draft is sealed.
    outbox: VecDeque<Outgoing>,
    /// Messages the server will never take, until the app has made a note of each.
    failed: Vec<NotSent>,
    /// Messages opened and not yet stored by the app, oldest first.
    inbox: VecDeque<Kept>,
    /// When each (channel, member) was last asked to hand their keys over again.
    asked_keys: HashMap<(String, String), i64>,
    /// When the fallback prekey the server holds for this device was made. Zero in
    /// state saved by versions up to 0.1.2, which never replaced it: it is replaced at
    /// the next sync.
    fallback_made: i64,
    /// A new fallback prekey the server has not yet been seen to take. It is offered
    /// again until it has, and no other is made meanwhile. Making one destroys the one
    /// before the last, and the server may still be handing that one out.
    fallback_waiting: Option<SignedKey>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    v: u32,
    address: ServerAddress,
    device: String,
    server_id: String,
    operator: bool,
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    may_create: bool,
    keys_published: bool,
    messenger: String,
    channels: Vec<Channel>,
    asked: Vec<Asked>,
    outbox: Vec<Outgoing>,
    // Absent from state saved by versions up to 0.1.1.
    #[serde(default)]
    inbox: Vec<Kept>,
    #[serde(default)]
    invites: Vec<Invite>,
    #[serde(default)]
    drafts: Vec<Draft>,
    #[serde(default)]
    failed: Vec<NotSent>,
    // Absent from state saved by versions up to 0.1.2.
    #[serde(default)]
    fallback_made: i64,
    #[serde(default)]
    fallback_waiting: Option<SignedKey>,
}

/// The server's rule for names: some characters, no spaces at the ends, nothing unprintable.
fn valid_name(name: &str, max_chars: usize) -> bool {
    let count = name.chars().count();
    count >= 1 && count <= max_chars && name.trim() == name && !name.chars().any(char::is_control)
}

/// Whether `device` could be called `name` in a channel: names are unique in a channel,
/// whatever the capitals.
fn name_is_free(channel: &Channel, device: &str, name: &str) -> Result<(), ClientError> {
    if !valid_name(name, 32) {
        return Err(ClientError::Invalid("a name is 1 to 32 characters"));
    }
    let taken = channel
        .members
        .iter()
        .any(|member| member.device != device && member.name.to_lowercase() == name.to_lowercase());
    if taken { Err(ClientError::Invalid("someone else in this channel has that name")) } else { Ok(()) }
}

fn text(value: &Value, what: &'static str) -> Result<String, ClientError> {
    value.as_str().map(str::to_owned).ok_or(ClientError::Untrusted(what))
}

fn signed(value: &Value, what: &'static str) -> Result<Signed, ClientError> {
    serde_json::from_value(value.clone()).map_err(|_| ClientError::Untrusted(what))
}

/// Checks a channel's record as the server shows it (`shown["channel"]`, with the
/// owner's key in `shown["owner_key"]`): the key must be the one `owner` names, and the
/// record must be signed by it and be about this channel. Returns it with the key.
fn checked_record(shown: &Value, channel: &str, owner: &str) -> Result<(ChannelRecord, Vec<u8>), ClientError> {
    let owner_key =
        shown["owner_key"].as_str().and_then(unb64).ok_or(ClientError::Untrusted("the owner's key is missing"))?;
    if keys::device_id(&owner_key) != owner {
        return Err(ClientError::Untrusted("the channel is not owned by who the invite says"));
    }
    let record: ChannelRecord = signed(&shown["channel"], "the channel's details are missing")?
        .open(&owner_key)
        .map_err(|_| ClientError::Untrusted("the channel's details are not signed by its owner"))?;
    if record.id != channel || record.owner != owner {
        return Err(ClientError::Untrusted("the channel's details are for another channel"));
    }
    Ok((record, owner_key))
}

impl Account {
    // ------------------------------------------------------------------ getting in

    /// Registers this device on a server and, if it is let straight in, publishes its
    /// messaging keys. Where the operator must approve new devices the account comes
    /// back not yet [`Account::approved`]; [`Account::sync`] finishes the job later.
    pub fn join(address: &ServerAddress, way_in: &WayIn, keys: &dyn DeviceKeys) -> Result<Account, ClientError> {
        let api = Api::new(address)?;
        let info = api.call(Method::GET, "/v1/server", None, None)?;
        let server_id = text(&info["server_id"], "server description")?;

        let mut body = json!({
            "signing_key": key_b64(&keys.signing_key_der()),
            "agreement_key": key_b64(&keys.agreement_key_der()),
            "agreement_sig": keys.agreement_signature(),
        });
        if let Some(token) = &way_in.token {
            body["token"] = json!(token);
        } else if let Some(password) = &way_in.password {
            body["password"] = json!(password);
        }
        // If the answer is lost on the way, the server may have this device already, and
        // an operator token is then spent. Asking again with the same keys is safe: the
        // server answers for the device it has.
        let mut tries = 0;
        let reply = loop {
            tries += 1;
            match api.call(Method::POST, "/v1/devices", None, Some(body.clone())) {
                Err(ClientError::Unreachable) if tries < 3 => {}
                other => break other?,
            }
        };

        let device = keys::device_id(&keys.signing_key_der());
        let mut account = Account {
            address: address.clone(),
            api,
            messenger: Messenger::new(&device),
            device,
            server_id,
            operator: reply["operator"] == true,
            admin: false,
            may_create: false,
            keys_published: false,
            session: None,
            channels: BTreeMap::new(),
            asked: Vec::new(),
            invites: Vec::new(),
            drafts: VecDeque::new(),
            outbox: VecDeque::new(),
            failed: Vec::new(),
            inbox: VecDeque::new(),
            asked_keys: HashMap::new(),
            fallback_made: 0,
            fallback_waiting: None,
        };
        if reply["status"] == "active" {
            // The server has this device now, so the account is kept even if the rest
            // cannot be done this minute: [`Account::sync`] finishes it. Throwing the
            // account away here would leave the server with a device nobody holds.
            match account.publish_keys(keys).and_then(|()| account.learn_roles(keys)) {
                Err(error) if never(&error).is_some() => return Err(error),
                _ => {}
            }
        }
        Ok(account)
    }

    /// Asks the server what this device is on it.
    fn learn_roles(&mut self, keys: &dyn DeviceKeys) -> Result<(), ClientError> {
        let me = self.request(keys, Method::GET, "/v1/devices/me", None)?;
        self.set_roles(&me);
        Ok(())
    }

    /// Uses an operator token, made on the machine the server runs on, to make this
    /// device one of the server's operators. It keeps its identity and its channels,
    /// where joining again with the token would mean starting as a new device. If it
    /// was still waiting for approval, the token lets it in as well.
    ///
    /// The token is shown only to the server the link is for, which must be this
    /// account's: any other server could use it there.
    pub fn become_operator(&mut self, keys: &dyn DeviceKeys, link: &Link) -> Result<(), ClientError> {
        if link.server.fingerprint != self.address.fingerprint {
            return Err(ClientError::WrongServer);
        }
        let token = link.server_token.as_ref().ok_or(ClientError::BadLink)?;
        let me = self.request(keys, Method::POST, "/v1/operator/claim", Some(json!({ "token": token })))?;
        self.set_roles(&me);
        if !self.keys_published {
            // The token is spent and the role is this device's now, whatever happens
            // here: [`Account::sync`] finishes the job if this cannot be done just yet.
            match self.publish_keys(keys) {
                Err(error) if never(&error).is_some() => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// Takes the server's word for what this device is on it. Returns whether it is news.
    fn set_roles(&mut self, me: &Value) -> bool {
        let (Some(operator), Some(admin), Some(may_create)) =
            (me["operator"].as_bool(), me["admin"].as_bool(), me["may_create"].as_bool())
        else {
            return false;
        };
        let news = (operator, admin, may_create) != (self.operator, self.admin, self.may_create);
        (self.operator, self.admin, self.may_create) = (operator, admin, may_create);
        news
    }

    pub fn address(&self) -> &ServerAddress {
        &self.address
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// Whether this device runs the server: it used an operator token, when it joined
    /// or since ([`Account::become_operator`]).
    pub fn operator(&self) -> bool {
        self.operator
    }

    /// Whether an operator has made this device a server admin, to help run the server.
    pub fn server_admin(&self) -> bool {
        self.admin
    }

    /// Whether the server lets this device create channels. The people who run a server
    /// always may.
    pub fn may_create(&self) -> bool {
        self.may_create || self.operator || self.admin
    }

    /// False while the device is still waiting for the operator's approval.
    pub fn approved(&self) -> bool {
        self.keys_published
    }

    pub fn channels(&self) -> impl Iterator<Item = &Channel> {
        self.channels.values()
    }

    pub fn channel(&self, id: &str) -> Option<&Channel> {
        self.channels.get(id)
    }

    /// Channels this device has asked to join and not yet been let into.
    pub fn asked(&self) -> impl Iterator<Item = &str> {
        self.asked.iter().map(|asked| asked.channel.as_str())
    }

    /// Why a channel this device asked to join has not been taken up although its owner
    /// let the device in: what the server showed of it failed a check. `None` if the
    /// owner simply has not answered yet.
    pub fn asked_trouble(&self, channel: &str) -> Option<&str> {
        self.asked.iter().find(|asked| asked.channel == channel).and_then(|asked| asked.trouble.as_deref())
    }

    /// How many things are waiting for the server to take them: messages, and the key
    /// hand-overs that go with them.
    pub fn unsent(&self) -> usize {
        self.drafts.len() + self.outbox.len()
    }

    /// The IDs of the messages [`Account::send`] took that the server has not yet taken.
    ///
    /// A message is in exactly one of three places. It is here; or it is in
    /// [`Account::not_sent`]; or the server has it, and the engine keeps nothing of it.
    pub fn waiting(&self) -> Vec<String> {
        let sealed = self.outbox.iter().filter_map(|queued| queued.id.clone());
        sealed.chain(self.drafts.iter().map(|draft| draft.id.clone())).collect()
    }

    /// The messages the server will never take, each until [`Account::stored`] is given
    /// its ID.
    pub fn not_sent(&self) -> &[NotSent] {
        &self.failed
    }

    /// Every message opened and not yet [`Account::stored`], oldest first. A sync that
    /// succeeds returns these too; this is for after one that failed part of the way,
    /// which may have opened messages before it did.
    pub fn received(&self) -> Vec<Event> {
        self.inbox.iter().map(|kept| kept.event.clone()).collect()
    }

    /// The app has stored the messages with these IDs, somewhere that survives a crash:
    /// messages that arrived, and its note that one of its own was [`Account::not_sent`].
    /// The engine forgets them. Save the state afterwards.
    pub fn stored(&mut self, ids: &[String]) {
        self.inbox.retain(|kept| match &kept.event {
            Event::Message { id, .. } | Event::Unreadable { id, .. } => !ids.contains(id),
            Event::ChannelsChanged => false,
        });
        self.failed.retain(|failed| !ids.contains(&failed.id));
    }

    // ------------------------------------------------------------------ signing in

    fn token(&mut self, keys: &dyn DeviceKeys) -> Result<String, ClientError> {
        if let Some(session) = &self.session
            && session.expires > now()
        {
            return Ok(session.token.clone());
        }
        let asked = json!({ "device_id": self.device });
        let reply = self.api.call(Method::POST, "/v1/sessions/challenge", None, Some(asked))?;
        let challenge = text(&reply["challenge"], "sign-in challenge")?;
        let signature = b64(&keys.sign(&keys::session_message(&self.server_id, &challenge)));
        let body = json!({ "device_id": self.device, "challenge": challenge, "signature": signature });
        let reply = self.api.call(Method::POST, "/v1/sessions", None, Some(body))?;
        let token = text(&reply["token"], "session")?;
        // Renew a minute early rather than be caught out mid-request.
        let expires = now() + reply["expires_in"].as_i64().unwrap_or(0) - 60;
        self.session = Some(Session { token: token.clone(), expires });
        Ok(token)
    }

    /// A signed-in request. A session the server no longer accepts is renewed once.
    fn request(
        &mut self,
        keys: &dyn DeviceKeys,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ClientError> {
        for attempt in 0..2 {
            let token = self.token(keys)?;
            match self.api.call(method.clone(), path, Some(&token), body.clone()) {
                Err(ClientError::Refused { status: 401, .. }) if attempt == 0 => self.session = None,
                Err(ClientError::Refused { status: 403, message }) if message == "awaiting approval" => {
                    return Err(ClientError::AwaitingApproval);
                }
                other => return other,
            }
        }
        unreachable!("the second attempt always returns")
    }

    // ------------------------------------------------------------------ own keys

    fn publish_keys(&mut self, keys: &dyn DeviceKeys) -> Result<(), ClientError> {
        let prekeys = self.messenger.new_prekeys(PREKEY_TARGET, true);
        self.upload_keys(keys, prekeys)?;
        self.keys_published = true;
        self.fallback_made = now();
        Ok(())
    }

    fn upload_keys(&mut self, keys: &dyn DeviceKeys, prekeys: deaddrop_crypto::Prekeys) -> Result<(), ClientError> {
        let record = Signed::seal(&self.messenger.keys(now()), |message| keys.sign(message));
        let body = json!({ "keys": record, "one_time": prekeys.one_time, "fallback": prekeys.fallback });
        self.request(keys, Method::PUT, "/v1/keys", Some(body))?;
        Ok(())
    }

    /// Uploads more one-time prekeys when other members have used most of them up, and
    /// a new fallback prekey when the one the server holds is a week old.
    ///
    /// The fallback is what the server hands out when the one-time prekeys are gone, to
    /// everyone, for as long as it is there. Replacing it on a schedule bounds how long
    /// any session started with one stays exposed to a later theft of this device's
    /// keys (docs/PROTOCOL.md section 6).
    fn top_up_prekeys(&mut self, keys: &dyn DeviceKeys, save: Save) -> Result<(), ClientError> {
        let status = self.request(keys, Method::GET, "/v1/keys", None)?;
        let held = status["one_time"].as_u64().unwrap_or(0);
        let low = held < PREKEY_LOW;
        let fallback_due = status["fallback"] != true || now() - self.fallback_made >= FALLBACK_LIFETIME_SECONDS;
        if !low && !fallback_due && self.fallback_waiting.is_none() {
            return Ok(());
        }
        let wanted = if low { PREKEY_TARGET - held as usize } else { 0 };
        let mut prekeys = self.messenger.new_prekeys(wanted, fallback_due && self.fallback_waiting.is_none());
        if let Some(made) = prekeys.fallback.take() {
            self.fallback_waiting = Some(made);
        }
        prekeys.fallback = self.fallback_waiting.clone();
        // The new private halves are stored before the public halves are given out,
        // along with the fallback that is on its way.
        save(&self.to_bytes());
        self.upload_keys(keys, prekeys)?;
        if self.fallback_waiting.take().is_some() {
            self.fallback_made = now();
            save(&self.to_bytes());
        }
        Ok(())
    }

    // ------------------------------------------------------------------ running a server

    /// Which ways in the server accepts. Operator only.
    pub fn ways_in(&mut self, keys: &dyn DeviceKeys) -> Result<WaysIn, ClientError> {
        let reply = self.request(keys, Method::GET, "/v1/operator/settings", None)?;
        Ok(WaysIn {
            open: reply["open"] == true,
            tokens: reply["tokens"] == true,
            approval: reply["approval"] == true,
            password: reply["password"] == true,
            anyone_creates: reply["anyone_creates"] == true,
        })
    }

    /// Says whether any device may create channels on the server, or only its operators
    /// and server admins. Operator only.
    pub fn set_anyone_creates(&mut self, keys: &dyn DeviceKeys, anyone: bool) -> Result<(), ClientError> {
        let ways = self.ways_in(keys)?;
        let body = json!({
            "open": ways.open, "tokens": ways.tokens, "approval": ways.approval, "anyone_creates": anyone,
        });
        self.request(keys, Method::PUT, "/v1/operator/settings", Some(body))?;
        Ok(())
    }

    /// Makes a device on the server a server admin, or takes that away. Operator only.
    pub fn set_server_admin(&mut self, keys: &dyn DeviceKeys, device: &str, admin: bool) -> Result<(), ClientError> {
        let path = format!("/v1/operator/devices/{device}/admin");
        self.request(keys, Method::PUT, &path, Some(json!({ "admin": admin })))?;
        Ok(())
    }

    /// Switches ways in on and off (`password` is ignored here: see
    /// [`Account::set_server_password`]). Operator only.
    pub fn set_ways_in(&mut self, keys: &dyn DeviceKeys, ways: &WaysIn) -> Result<(), ClientError> {
        let body = json!({ "open": ways.open, "tokens": ways.tokens, "approval": ways.approval });
        self.request(keys, Method::PUT, "/v1/operator/settings", Some(body))?;
        Ok(())
    }

    /// Sets the server password, or removes it with `None`. Operator only.
    pub fn set_server_password(&mut self, keys: &dyn DeviceKeys, password: Option<&str>) -> Result<(), ClientError> {
        self.request(keys, Method::PUT, "/v1/operator/password", Some(json!({ "password": password })))?;
        Ok(())
    }

    /// Devices registered and waiting for approval. For operators and server admins.
    pub fn waiting_devices(&mut self, keys: &dyn DeviceKeys) -> Result<Vec<String>, ClientError> {
        let reply = self.request(keys, Method::GET, "/v1/operator/devices", None)?;
        let devices = reply["devices"].as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(devices
            .iter()
            .filter(|device| device["status"] == "pending")
            .filter_map(|device| device["device_id"].as_str().map(str::to_owned))
            .collect())
    }

    /// Every device registered on the server. For operators and server admins. The
    /// server knows devices by ID alone: names exist only inside channels.
    pub fn devices(&mut self, keys: &dyn DeviceKeys) -> Result<Vec<ServerDevice>, ClientError> {
        let reply = self.request(keys, Method::GET, "/v1/operator/devices", None)?;
        let devices = reply["devices"].as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(devices
            .iter()
            .filter_map(|device| {
                Some(ServerDevice {
                    device: device["device_id"].as_str()?.to_owned(),
                    waiting: device["status"] == "pending",
                    operator: device["operator"] == true,
                    admin: device["admin"] == true,
                })
            })
            .collect())
    }

    /// Approves a waiting device. For operators and server admins.
    pub fn approve_device(&mut self, keys: &dyn DeviceKeys, device: &str) -> Result<(), ClientError> {
        self.request(keys, Method::POST, &format!("/v1/operator/devices/{device}/approve"), None)?;
        Ok(())
    }

    /// Removes a device from the server altogether. For operators and server admins,
    /// though a server admin cannot remove an operator or another server admin.
    pub fn remove_device(&mut self, keys: &dyn DeviceKeys, device: &str) -> Result<(), ClientError> {
        self.request(keys, Method::DELETE, &format!("/v1/operator/devices/{device}"), None)?;
        Ok(())
    }

    // ------------------------------------------------------------------ channels

    /// Creates a channel owned by this device. Returns its ID. The server may keep this
    /// for the people who run it ([`Account::may_create`]).
    pub fn create_channel(
        &mut self,
        keys: &dyn DeviceKeys,
        name: &str,
        my_name: &str,
        max_age: u64,
    ) -> Result<String, ClientError> {
        let id = random_id();
        let record = ChannelRecord {
            v: 1,
            id: id.clone(),
            name: name.to_owned(),
            owner: self.device.clone(),
            max_age,
            version: 1,
            issued: now(),
            admins: Vec::new(),
        };
        let members = vec![RosterMember { device: self.device.clone(), name: my_name.to_owned(), since: 1 }];
        let roster = Roster {
            v: 1,
            channel: id.clone(),
            version: 1,
            members: members.clone(),
            issued: now(),
            by: self.device.clone(),
        };
        let body = json!({
            "channel": Signed::seal(&record, |message| keys.sign(message)),
            "roster": Signed::seal(&roster, |message| keys.sign(message)),
        });
        self.request(keys, Method::POST, "/v1/channels", Some(body))?;
        self.messenger.set_roster(&id, 1, std::slice::from_ref(&self.device));
        self.channels.insert(
            id.clone(),
            Channel {
                id: id.clone(),
                name: name.to_owned(),
                owner: self.device.clone(),
                max_age,
                record_version: 1,
                roster_version: 1,
                admins: Vec::new(),
                members,
                left: Vec::new(),
                confirmed: Vec::new(),
                missing: Vec::new(),
                unlisted: false,
                distrusted: Vec::new(),
                trouble: None,
            },
        );
        Ok(id)
    }

    fn owned(&self, channel: &str) -> Result<&Channel, ClientError> {
        let found = self.channels.get(channel).ok_or(ClientError::UnknownChannel)?;
        if found.owner == self.device { Ok(found) } else { Err(ClientError::NotOwner) }
    }

    /// A channel this device owns or is an admin of.
    fn managed(&self, channel: &str) -> Result<&Channel, ClientError> {
        let found = self.channels.get(channel).ok_or(ClientError::UnknownChannel)?;
        if found.manages(&self.device) { Ok(found) } else { Err(ClientError::NotManager) }
    }

    /// A link that lets its holder ask to join this channel. For the owner and admins.
    ///
    /// The link holds a secret made here and remembered here, which the server never
    /// sees. Whoever asks with the link stamps their request with it, and that stamp is
    /// what [`Account::join_requests`] goes by: so a request made with this link is this
    /// device's to answer, and no other admin's. Save the state afterwards: an invite
    /// this device has forgotten lets nobody in.
    pub fn invite_to_channel(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        uses: u32,
        ttl_seconds: u64,
    ) -> Result<Link, ClientError> {
        let owner = self.managed(channel)?.owner.clone();
        let body = json!({ "uses": uses, "ttl": ttl_seconds });
        let reply = self.request(keys, Method::POST, &format!("/v1/channels/{channel}/invites"), Some(body))?;
        let invite = ChannelInvite {
            channel: channel.to_owned(),
            owner,
            token: text(&reply["token"], "invite")?,
            secret: random_token(),
        };
        self.invites.push(Invite {
            channel: channel.to_owned(),
            secret: invite.secret.clone(),
            expires: now().saturating_add(i64::try_from(ttl_seconds).unwrap_or(i64::MAX)),
            uses_left: uses,
            admitted: Vec::new(),
        });
        Ok(Link { server: self.address.clone(), server_token: None, channel: Some(invite) })
    }

    /// A link that lets a new device onto the server. For operators and server admins.
    pub fn invite_to_server(
        &mut self,
        keys: &dyn DeviceKeys,
        uses: u32,
        ttl_seconds: u64,
    ) -> Result<Link, ClientError> {
        let body = json!({ "uses": uses, "ttl": ttl_seconds });
        let reply = self.request(keys, Method::POST, "/v1/operator/invites", Some(body))?;
        let token = text(&reply["token"], "invite")?;
        Ok(Link { server: self.address.clone(), server_token: Some(token), channel: None })
    }

    /// Asks to join the channel a link invites to, under `my_name`.
    ///
    /// Before asking, the channel the server shows is checked against the invite: it
    /// must be signed by the owner the invite names.
    ///
    /// The request carries a stamp made with the invite's secret, over this device's ID
    /// and `my_name`. The owner's phone lets in only a device whose stamp checks out,
    /// so the server cannot pass another device, or another name, off as this one.
    pub fn ask_to_join(&mut self, keys: &dyn DeviceKeys, link: &Link, my_name: &str) -> Result<(), ClientError> {
        let invite = link.channel.as_ref().ok_or(ClientError::BadLink)?;
        if link.server.fingerprint != self.address.fingerprint {
            return Err(ClientError::WrongServer);
        }
        self.verified_record(keys, &invite.channel, &invite.owner)?;
        let stamp = keys::join_stamp(&invite.secret, &invite.channel, &self.device, my_name);
        let body = json!({ "token": invite.token, "name": my_name, "stamp": stamp });
        self.request(keys, Method::POST, &format!("/v1/channels/{}/join-requests", invite.channel), Some(body))?;
        self.asked.retain(|asked| asked.channel != invite.channel);
        self.asked.push(Asked { channel: invite.channel.clone(), owner: invite.owner.clone(), trouble: None });
        Ok(())
    }

    /// Who is asking to join a channel this device owns or is an admin of, with an
    /// invite this device made.
    ///
    /// Only requests stamped with an invite this device made are returned: the device
    /// and the name in each are the ones the invite's holder stamped, not merely what
    /// the server says. The server shows each inviter their own, and anything else it
    /// lists here is declined.
    pub fn join_requests(&mut self, keys: &dyn DeviceKeys, channel: &str) -> Result<Vec<JoinRequest>, ClientError> {
        Ok(self.stamped_requests(keys, channel)?.into_iter().map(|(request, _)| request).collect())
    }

    /// The requests to join `channel` whose stamps check out, each with the secret of
    /// the invite it was stamped with.
    fn stamped_requests(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
    ) -> Result<Vec<(JoinRequest, String)>, ClientError> {
        self.managed(channel)?;
        let reply = self.request(keys, Method::GET, &format!("/v1/channels/{channel}/join-requests"), None)?;
        let (mut stamped, mut unstamped) = (Vec::new(), Vec::new());
        for entry in reply["requests"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let device = text(&entry["device_id"], "join request")?;
            let name = entry["name"].as_str().unwrap_or_default();
            let stamp = entry["stamp"].as_str().unwrap_or_default();
            let invite = self.invites.iter().find(|invite| {
                invite.channel == channel
                    && !invite.admitted.contains(&device)
                    && keys::join_stamp_matches(&invite.secret, channel, &device, name, stamp)
            });
            match invite {
                Some(invite) => stamped.push((JoinRequest { device, name: name.to_owned() }, invite.secret.clone())),
                None => unstamped.push(device),
            }
        }
        // A request with no good stamp can never be let in: not one of this device's
        // invites, or one already used up, or something the server made up. It is
        // declined, so that an honest server does not keep it and its sender waiting.
        for device in unstamped.iter().filter(|device| is_base32(device, keys::DEVICE_ID_LEN)) {
            match self.request(keys, Method::DELETE, &format!("/v1/channels/{channel}/join-requests/{device}"), None) {
                Ok(_) | Err(ClientError::Refused { .. }) => {}
                Err(other) => return Err(other),
            }
        }
        // An invite that has run out is kept only while someone is still asking under it.
        let time = now();
        self.invites.retain(|invite| {
            invite.channel != channel
                || invite.expires > time
                || stamped.iter().any(|(_, secret)| *secret == invite.secret)
        });
        Ok(stamped)
    }

    /// Lets a device that has asked into the channel, by signing a new roster with it in.
    ///
    /// Only a device whose request is stamped with one of this device's invites can be
    /// let in, and under the name it stamped.
    pub fn admit(&mut self, keys: &dyn DeviceKeys, channel: &str, device: &str) -> Result<(), ClientError> {
        let requests = self.stamped_requests(keys, channel)?;
        let found = requests.into_iter().find(|(request, _)| request.device == device);
        let (request, secret) = found.ok_or(ClientError::Refused { status: 404, message: "no such request".into() })?;
        let current = self.managed(channel)?;
        // They are a member from the roster this makes. If they were in the channel
        // before and are still listed, this entry takes the old one's place.
        let since = current.roster_version + 1;
        let mut members = current.members.clone();
        members.retain(|member| member.device != request.device);
        members.push(RosterMember { device: request.device.clone(), name: request.name, since });
        self.publish_roster(keys, channel, members)?;
        // That use of the invite is spent.
        for invite in self.invites.iter_mut().filter(|invite| invite.secret == secret) {
            invite.uses_left = invite.uses_left.saturating_sub(1);
            invite.admitted.push(request.device.clone());
        }
        self.invites.retain(|invite| invite.uses_left > 0);
        Ok(())
    }

    /// Removes a member, by signing a new roster without them. For the owner and
    /// admins, though only the owner can remove an admin, and nobody the owner.
    pub fn remove(&mut self, keys: &dyn DeviceKeys, channel: &str, device: &str) -> Result<(), ClientError> {
        let current = self.managed(channel)?;
        if device == current.owner {
            return Err(ClientError::Invalid("a channel's owner cannot be removed from it"));
        }
        let mut members = current.members.clone();
        members.retain(|member| member.device != device);
        self.publish_roster(keys, channel, members)
    }

    /// Makes a member an admin of a channel, or takes that away. Owner only.
    ///
    /// An admin can make invites, let people in and remove members. Who the admins are
    /// is part of the channel's details, which only the owner signs, so nobody else can
    /// make one. Taking it away comes with a member list newly signed by the owner, in
    /// case the one in force was signed by the admin who is one no longer.
    pub fn set_admin(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        device: &str,
        admin: bool,
    ) -> Result<(), ClientError> {
        let current = self.owned(channel)?.clone();
        let mut admins = current.admins.clone();
        admins.retain(|held| held != device);
        if admin {
            if device == current.owner || current.name_of(device).is_none() {
                return Err(ClientError::Invalid("only a member of the channel can be made an admin of it"));
            }
            admins.push(device.to_owned());
        }
        if admins == current.admins {
            return Ok(());
        }
        let members = (!admin).then(|| current.members.clone());
        self.publish_record(keys, channel, &current.name, current.max_age, admins, members)
    }

    /// The next member list for `current`, signed by this device.
    fn signed_roster(&self, keys: &dyn DeviceKeys, current: &Channel, members: Vec<RosterMember>) -> Signed {
        let roster = Roster {
            v: 1,
            channel: current.id.clone(),
            version: current.roster_version + 1,
            members,
            issued: now(),
            by: self.device.clone(),
        };
        Signed::seal(&roster, |message| keys.sign(message))
    }

    fn publish_roster(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        mut members: Vec<RosterMember>,
    ) -> Result<(), ClientError> {
        let current = self.managed(channel)?.clone();
        let mine = current.owner == self.device;
        // Anyone who has left, by their own signed word, is dropped from the signed
        // list at the same time. Nobody is dropped on the server's word alone. An admin
        // who has left is the owner's to drop: a list must have every admin in it.
        members.retain(|member| {
            !current.confirmed.contains(&member.device) || (!mine && current.admins.contains(&member.device))
        });
        // An admin who is no longer to be a member is no longer to be an admin, and
        // that takes the owner's signature on the channel's details as well.
        let listed = |admin: &String| members.iter().any(|member| member.device == *admin);
        let admins: Vec<String> = current.admins.iter().filter(|admin| listed(admin)).cloned().collect();
        if admins != current.admins {
            if !mine {
                return Err(ClientError::NotOwner);
            }
            return self.publish_record(keys, channel, &current.name, current.max_age, admins, Some(members));
        }
        let body = json!({ "roster": self.signed_roster(keys, &current, members) });
        self.request(keys, Method::PUT, &format!("/v1/channels/{channel}/roster"), Some(body))?;
        self.refresh_channel(keys, channel, &current.owner)?;
        Ok(())
    }

    /// Changes a channel's maximum message age. Owner only.
    pub fn set_max_age(&mut self, keys: &dyn DeviceKeys, channel: &str, max_age: u64) -> Result<(), ClientError> {
        let current = self.owned(channel)?.clone();
        self.publish_record(keys, channel, &current.name, max_age, current.admins, None)
    }

    /// Renames a channel. Owner only.
    pub fn rename_channel(&mut self, keys: &dyn DeviceKeys, channel: &str, name: &str) -> Result<(), ClientError> {
        let current = self.owned(channel)?.clone();
        if !valid_name(name, 64) {
            return Err(ClientError::Invalid("a channel's name is 1 to 64 characters"));
        }
        self.publish_record(keys, channel, name, current.max_age, current.admins, None)
    }

    /// The safety number this device shares with another (`keys::safety_number`).
    pub fn safety_number(&self, device: &str) -> String {
        keys::safety_number(&self.device, device)
    }

    /// Changes this device's name in a channel. Returns whether it is done already.
    ///
    /// Names are part of the signed member list. The owner's own name changes at once.
    /// Anyone else's request travels to the owner as a sealed message, and the owner's
    /// phone signs the new list when it next collects.
    pub fn set_my_name(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        name: &str,
        save: Save,
    ) -> Result<bool, ClientError> {
        let held = self.channels.get(channel).ok_or(ClientError::UnknownChannel)?;
        name_is_free(held, &self.device, name)?;
        if held.owner == self.device {
            let device = self.device.clone();
            self.rename_member(keys, channel, &device, name)?;
            return Ok(true);
        }
        self.post(keys, channel, json!({ "t": "name", "name": name, "at": now() }), save)?;
        Ok(false)
    }

    /// As the owner: signs a member list with one member's name changed. Does nothing
    /// if the name is not allowed or is someone else's already.
    fn rename_member(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        device: &str,
        name: &str,
    ) -> Result<bool, ClientError> {
        let held = self.owned(channel)?;
        if name_is_free(held, device, name).is_err() || held.name_of(device).is_none_or(|current| current == name) {
            return Ok(false);
        }
        let mut members = held.members.clone();
        for member in &mut members {
            if member.device == device {
                member.name = name.to_owned();
            }
        }
        self.publish_roster(keys, channel, members)?;
        Ok(true)
    }

    /// As the owner: signs and publishes the channel's details and, if `members` is
    /// given, a new member list to take effect with them in one step.
    fn publish_record(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        name: &str,
        max_age: u64,
        admins: Vec<String>,
        members: Option<Vec<RosterMember>>,
    ) -> Result<(), ClientError> {
        let current = self.owned(channel)?.clone();
        let record = ChannelRecord {
            v: 1,
            id: current.id.clone(),
            name: name.to_owned(),
            owner: current.owner.clone(),
            max_age,
            version: current.record_version + 1,
            issued: now(),
            admins,
        };
        let mut body = json!({ "channel": Signed::seal(&record, |message| keys.sign(message)) });
        if let Some(members) = members {
            body["roster"] = json!(self.signed_roster(keys, &current, members));
        }
        self.request(keys, Method::PUT, &format!("/v1/channels/{channel}"), Some(body))?;
        self.refresh_channel(keys, channel, &current.owner)?;
        Ok(())
    }

    /// Leaves a channel, forgetting every key held for it.
    ///
    /// The server is given this device's signed word that it is leaving, which is what
    /// lets the owner's phone, or an admin's, take it off the member list without anyone
    /// being asked.
    ///
    /// A channel the server no longer shows this device ([`Channel::unlisted`]) is simply
    /// forgotten: there is nobody to tell.
    pub fn leave(&mut self, keys: &dyn DeviceKeys, channel: &str) -> Result<(), ClientError> {
        let held = self.channels.get(channel).ok_or(ClientError::UnknownChannel)?;
        if held.unlisted {
            self.forget(channel);
            return Ok(());
        }
        let body = json!({ "leave": self.signed_leave(keys, held) });
        self.request(keys, Method::DELETE, &format!("/v1/channels/{channel}/members/me"), Some(body))?;
        self.forget(channel);
        Ok(())
    }

    fn signed_leave(&self, keys: &dyn DeviceKeys, channel: &Channel) -> Signed {
        let leave = Leave {
            v: 1,
            channel: channel.id.clone(),
            device: self.device.clone(),
            roster: channel.roster_version,
            issued: now(),
        };
        Signed::seal(&leave, |message| keys.sign(message))
    }

    /// Deletes a channel for everyone. Owner only.
    ///
    /// The server is given the owner's signed word that the channel is deleted, which
    /// is what lets each member's phone give up the channel's keys.
    pub fn delete_channel(&mut self, keys: &dyn DeviceKeys, channel: &str) -> Result<(), ClientError> {
        if self.owned(channel)?.unlisted {
            self.forget(channel);
            return Ok(());
        }
        let body = json!({ "closed": self.signed_closed(keys, channel) });
        self.request(keys, Method::DELETE, &format!("/v1/channels/{channel}"), Some(body))?;
        self.forget(channel);
        Ok(())
    }

    fn signed_closed(&self, keys: &dyn DeviceKeys, channel: &str) -> Signed {
        let closed = Closed { v: 1, channel: channel.to_owned(), issued: now() };
        Signed::seal(&closed, |message| keys.sign(message))
    }

    /// Takes this device off the server: its memberships, anything waiting for it, and
    /// every channel it owns are deleted there. The account is of no use afterwards.
    ///
    /// For each channel it is in and does not own, it leaves its signed word that it
    /// has left, so that those channels' owners need not take the server's. For each
    /// channel it owns, it leaves its signed word that the channel is deleted, for the
    /// members' phones.
    pub fn leave_server(&mut self, keys: &dyn DeviceKeys) -> Result<(), ClientError> {
        let (mine, others): (Vec<&Channel>, Vec<&Channel>) =
            self.channels.values().partition(|channel| channel.owner == self.device);
        let leaves: Vec<Signed> = others.into_iter().map(|channel| self.signed_leave(keys, channel)).collect();
        let closed: Vec<Signed> = mine.into_iter().map(|channel| self.signed_closed(keys, &channel.id)).collect();
        self.request(keys, Method::DELETE, "/v1/devices/me", Some(json!({ "leaves": leaves, "closed": closed })))?;
        Ok(())
    }

    fn forget(&mut self, channel: &str) {
        self.channels.remove(channel);
        self.invites.retain(|invite| invite.channel != channel);
        self.messenger.forget_channel(channel);
        // What the app sent to this channel and the server has not taken now never goes.
        let sealed =
            self.outbox.iter().filter(|queued| queued.channel == channel).filter_map(|queued| queued.id.clone());
        let unsealed = self.drafts.iter().filter(|draft| draft.channel == channel).map(|draft| draft.id.clone());
        let lost: Vec<String> = sealed.chain(unsealed).collect();
        self.failed.extend(lost.into_iter().map(|id| NotSent {
            id,
            channel: channel.to_owned(),
            why: Why::NotInChannel,
        }));
        self.drafts.retain(|draft| draft.channel != channel);
        self.outbox.retain(|queued| queued.channel != channel);
        self.inbox.retain(|kept| match &kept.event {
            Event::Message { channel: of, .. } | Event::Unreadable { channel: of, .. } => of != channel,
            Event::ChannelsChanged => false,
        });
    }

    // ------------------------------------------------------------------ checking what the server says

    /// Fetches a channel's record and checks it: the owner's key must be the one
    /// `owner` names, and the record must be signed by it and be about this channel.
    fn verified_record(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        owner: &str,
    ) -> Result<(ChannelRecord, Vec<u8>), ClientError> {
        let shown = self.request(keys, Method::GET, &format!("/v1/channels/{channel}"), None)?;
        checked_record(&shown, channel, owner)
    }

    /// Brings one channel up to date. Returns whether anything changed.
    ///
    /// Nothing is taken on trust: the record must be signed by `owner`; the roster must
    /// be signed by `owner` or by an admin that record names, and list them all; neither
    /// may be older than what is already held, nor differ from it under the same
    /// version; and each member's messaging keys must be signed by the key their device
    /// ID in the roster is the hash of.
    ///
    /// If the record or the roster fails, the channel is not touched and the error says
    /// why. If one member's keys fail, that is about that member alone: they are listed
    /// as `distrusted`, nothing is sent to them, and the channel is otherwise brought up
    /// to date. Any member can publish keys of their own that fail, so it must cost
    /// nobody but them.
    ///
    /// Who has left is the one thing here the server says unsigned. It is believed far
    /// enough to stop sending to them (a server that lies about it gains nothing: it
    /// could simply not deliver), and no further. Only a member's own signed leave,
    /// checked here, counts as them having gone.
    fn refresh_channel(&mut self, keys: &dyn DeviceKeys, channel: &str, owner: &str) -> Result<bool, ClientError> {
        let before = self.channels.get(channel).cloned();
        // The record and the roster come in one answer, because each is checked against
        // the other.
        let view = self.request(keys, Method::GET, &format!("/v1/channels/{channel}/members"), None)?;
        let (record, _) = checked_record(&view, channel, owner)?;
        let roster_key = view["roster_key"]
            .as_str()
            .and_then(unb64)
            .ok_or(ClientError::Untrusted("the key the member list was signed with is missing"))?;
        let roster = open_roster(&record, &roster_key, &signed(&view["roster"], "the member list is missing")?).map_err(
            |_| {
                ClientError::Untrusted(
                    "the member list is not signed by the channel's owner or one of its admins, or leaves one of them out",
                )
            },
        )?;
        if !roster.members.iter().any(|member| member.device == self.device) {
            return Err(ClientError::Untrusted("the member list leaves this device out"));
        }
        if let Some(held) = &before {
            if record.version < held.record_version || roster.version < held.roster_version {
                return Err(ClientError::Untrusted("the server offered an older version than one already seen"));
            }
            // Under one version there is one record and one list. With more than one
            // person able to sign a list, two could be signed under the same version,
            // and a server must not be able to show this device first one and then the other.
            let same_record = record.version > held.record_version
                || (record.name == held.name && record.max_age == held.max_age && record.admins == held.admins);
            let same_roster = roster.version > held.roster_version || roster.members == held.members;
            if !(same_record && same_roster) {
                return Err(ClientError::Untrusted(
                    "the server offered something different under a version already seen",
                ));
            }
        }
        let mut left: Vec<String> = view["left"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let (mut confirmed, mut missing, mut distrusted) = (Vec::new(), Vec::new(), Vec::new());
        let leaves = view["leaves"].as_array().map(Vec::as_slice).unwrap_or_default();
        let entries = view["keys"].as_array().map(Vec::as_slice).unwrap_or_default();

        let mut active = Vec::new();
        for member in &roster.members {
            if member.device == self.device {
                active.push(member.device.clone());
                continue;
            }
            // Their own signed word that they have left, if the server holds one. The
            // owner cannot leave, so one in the owner's name is not looked at.
            let leave = leaves.iter().find(|leave| leave["device_id"] == member.device.as_str());
            let gone = member.device != owner
                && leave.is_some_and(|leave| {
                    let key = leave["signing_key"].as_str().and_then(unb64);
                    let signed = serde_json::from_value::<Signed>(leave["leave"].clone()).ok();
                    key.zip(signed).is_some_and(|(key, signed)| open_leave(channel, member, &key, &signed).is_ok())
                });
            if gone {
                confirmed.push(member.device.clone());
                if !left.contains(&member.device) {
                    left.push(member.device.clone());
                }
            }
            if left.contains(&member.device) {
                continue;
            }
            let Some(entry) = entries.iter().find(|entry| entry["device_id"] == member.device.as_str()) else {
                // The server has no such device any more: they took the server off
                // their phone, or its operator removed them, or it is hiding them.
                missing.push(member.device.clone());
                left.push(member.device.clone());
                continue;
            };
            if entry["messaging_keys"].is_null() {
                // Registered but not finished setting up: nothing can be sent to them yet.
                continue;
            }
            // Their keys must be signed by their own device, and be the ones this
            // device first saw for them.
            let signing_key = entry["signing_key"].as_str().and_then(unb64);
            let record = serde_json::from_value::<Signed>(entry["messaging_keys"].clone()).ok();
            let messaging = signing_key
                .zip(record)
                .and_then(|(key, record)| open_messaging_keys(&member.device, &key, &record).ok());
            if messaging.is_some_and(|messaging| self.messenger.add_peer(&messaging).is_ok()) {
                active.push(member.device.clone());
            } else {
                distrusted.push(member.device.clone());
            }
        }
        self.messenger.set_roster(channel, roster.version, &active);
        // Someone newly distrusted holds this device's sending ratchet, and the server
        // still delivers to them. A new one, which they are not given, shuts them out.
        let held = before.as_ref().map(|held| held.distrusted.as_slice()).unwrap_or_default();
        if distrusted.iter().any(|device| !held.contains(device)) {
            self.messenger.restart_sending(channel);
        }

        let after = Channel {
            id: channel.to_owned(),
            name: record.name,
            owner: owner.to_owned(),
            max_age: record.max_age,
            record_version: record.version,
            roster_version: roster.version,
            admins: record.admins,
            members: roster.members,
            left,
            confirmed,
            missing,
            unlisted: false,
            distrusted,
            trouble: None,
        };
        let changed = before.as_ref() != Some(&after);
        self.channels.insert(channel.to_owned(), after);
        self.asked.retain(|asked| asked.channel != channel);
        Ok(changed)
    }

    /// Brings one channel up to date and, on its owner's phone or an admin's, signs a
    /// member list without anyone who has left by their own signed word. A member the
    /// server only says has left, or whose device it no longer shows, stays in the list
    /// until someone removes them: what the server says is never what gets someone
    /// signed out.
    fn refresh_one(&mut self, keys: &dyn DeviceKeys, channel: &str, owner: &str) -> Result<bool, ClientError> {
        let changed = self.refresh_channel(keys, channel, owner)?;
        let Some(held) = self.channels.get(channel).filter(|held| held.manages(&self.device)) else {
            return Ok(changed);
        };
        // An admin who has left is the owner's alone to sign out.
        let mine = held.owner == self.device;
        if !held.confirmed.iter().any(|device| mine || !held.admins.contains(device)) {
            return Ok(changed);
        }
        let members = held.members.clone();
        match self.publish_roster(keys, channel, members) {
            Ok(()) => Ok(true),
            // Another phone that may sign the list got there first, most likely. This is
            // housekeeping, and what is true now shows the next time this device looks.
            Err(error @ ClientError::Refused { .. }) if never(&error).is_some() => Ok(changed),
            Err(error) => Err(error),
        }
    }

    /// Notes why a channel was not believed. A channel already held stays as it was
    /// last verified. One this device was waiting to be let into is not taken up.
    /// Returns whether that is news.
    fn troubled(&mut self, channel: &str, error: &ClientError) -> bool {
        let why = match error {
            ClientError::Untrusted(what) => (*what).to_owned(),
            other => other.to_string(),
        };
        let held = self.channels.get_mut(channel).map(|held| &mut held.trouble);
        let asked = self.asked.iter_mut().find(|asked| asked.channel == channel).map(|asked| &mut asked.trouble);
        let Some(trouble) = held.or(asked) else { return false };
        let news = trouble.as_deref() != Some(why.as_str());
        *trouble = Some(why);
        news
    }

    /// Brings every channel up to date. Returns whether anything changed.
    ///
    /// A channel that does not check out is left as it was, with a note of why
    /// ([`Channel::trouble`]), and the rest are still brought up to date: one channel
    /// must not be able to stop the others, or stop the queue being collected. Only a
    /// server that cannot be reached, or is itself in trouble, ends it early.
    fn refresh(&mut self, keys: &dyn DeviceKeys) -> Result<bool, ClientError> {
        let list = self.request(keys, Method::GET, "/v1/channels", None)?;
        let ids = |field: &str| -> Vec<String> {
            let entries = list[field].as_array().map(Vec::as_slice).unwrap_or_default();
            entries.iter().filter_map(|entry| entry["id"].as_str().or(entry.as_str()).map(str::to_owned)).collect()
        };
        let (mine, still_asking) = (ids("channels"), ids("requests"));

        let mut changed = self.set_roles(&list["me"]);
        for channel in &mine {
            // Who should own it: what is already held, or what the invite said.
            let owner = self.channels.get(channel).map(|held| held.owner.clone());
            let owner = owner.or_else(|| self.asked.iter().find(|a| a.channel == *channel).map(|a| a.owner.clone()));
            // A channel nobody invited this device to cannot be checked, so it is ignored.
            let Some(owner) = owner else { continue };
            match self.refresh_one(keys, channel, &owner) {
                Ok(moved) => changed |= moved,
                Err(error) if never(&error).is_none() => return Err(error),
                Err(error) => changed |= self.troubled(channel, &error),
            }
        }
        // Channels held here that the server no longer shows this device. Its saying so
        // is not enough to give up a channel's keys: that takes the owner's signature,
        // on a roster without this device or on the channel's deletion.
        let proofs = list["removed"].as_array().cloned().unwrap_or_default();
        let gone: Vec<String> = self.channels.keys().filter(|id| !mine.contains(id)).cloned().collect();
        for channel in gone {
            let proved = self.channels.get(&channel).is_some_and(|held| {
                proofs.iter().any(|proof| proof["id"] == channel.as_str() && self.removal_proved(held, proof))
            });
            if proved {
                self.forget(&channel);
                changed = true;
            } else if let Some(held) = self.channels.get_mut(&channel).filter(|held| !held.unlisted) {
                held.unlisted = true;
                changed = true;
            }
        }
        // Proofs that have done their job (or are for channels not held here) need be
        // kept by the server no longer. One that failed its check is left where it is.
        for proof in &proofs {
            if let Some(id) = proof["id"].as_str().filter(|id| !self.channels.contains_key(*id)) {
                // A refusal is not worth stopping for: the server lets the proof go in time.
                match self.request(keys, Method::DELETE, &format!("/v1/channels/{id}/removal"), None) {
                    Err(error) if never(&error).is_none() => return Err(error),
                    _ => {}
                }
            }
        }
        // A channel the owner has let this device into is no longer in `still_asking`.
        // If it did not check out it is not among the channels held either, and is kept
        // here, with the reason, to be looked at again next time.
        let asking_before = self.asked.len();
        self.asked.retain(|asked| still_asking.contains(&asked.channel) || mine.contains(&asked.channel));
        Ok(changed || self.asked.len() != asking_before)
    }

    /// Whether what the server offers proves, by signature, that this device is out of a
    /// channel it holds: the owner has signed that the channel is deleted, or a roster
    /// newer than the one held, signed by the owner or an admin, does not list this
    /// device.
    ///
    /// Whether the roster's signer is an admin is settled by the owner's channel record
    /// that comes with the proof, which must be no older than the one held. A proof from
    /// before there were admins has neither that nor the signer's key: its roster must
    /// then be the owner's own.
    fn removal_proved(&self, held: &Channel, proof: &Value) -> bool {
        let Some(key) = proof["owner_key"].as_str().and_then(unb64) else { return false };
        if let Ok(closed) = serde_json::from_value::<Signed>(proof["closed"].clone()) {
            return open_closed(&held.id, &held.owner, &key, &closed).is_ok();
        }
        let Ok(roster) = serde_json::from_value::<Signed>(proof["roster"].clone()) else { return false };
        let record = if proof["channel"].is_null() {
            if keys::device_id(&key) != held.owner {
                return false;
            }
            ChannelRecord {
                v: 1,
                id: held.id.clone(),
                name: held.name.clone(),
                owner: held.owner.clone(),
                max_age: held.max_age,
                version: held.record_version,
                issued: 0,
                admins: Vec::new(),
            }
        } else {
            match checked_record(proof, &held.id, &held.owner) {
                Ok((record, _)) if record.version >= held.record_version => record,
                _ => return false,
            }
        };
        let signer = proof["roster_key"].as_str().and_then(unb64).unwrap_or(key);
        open_removal(&record, &self.device, held.roster_version, &signer, &roster).is_ok()
    }

    // ------------------------------------------------------------------ sending

    /// Starts a private session with every member there is none with yet.
    fn connect_members(&mut self, keys: &dyn DeviceKeys, channel: &str) -> Result<(), ClientError> {
        let missing = self.messenger.missing_sessions(channel)?;
        if missing.is_empty() {
            return Ok(());
        }
        let path = format!("/v1/channels/{channel}/keys/claim");
        let reply = self.request(keys, Method::POST, &path, Some(json!({ "devices": missing })))?;
        for claimed in reply["claimed"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let device = text(&claimed["device_id"], "claimed keys")?;
            let prekey: SignedKey = serde_json::from_value(claimed["prekey"].clone())
                .map_err(|_| ClientError::MemberNotReady(device.clone()))?;
            self.messenger
                .start_session(&device, &prekey)
                .map_err(|_| ClientError::Untrusted("a prekey is not signed by the member it is said to be from"))?;
        }
        Ok(())
    }

    /// Takes a text message for a channel and returns the ID it is known by from here
    /// on. Nothing is sent: [`Account::flush`] does that, and so does every sync.
    ///
    /// `save` is called with the message in the state, so from the moment this returns
    /// the message is kept until the server has taken it or has refused it for good.
    /// [`Account::waiting`] and [`Account::not_sent`] say which, by this ID.
    pub fn send(&mut self, channel: &str, text: &str, save: Save) -> Result<String, ClientError> {
        self.sendable(channel)?;
        let id = random_id();
        let payload = json!({ "t": "text", "body": text, "at": now() }).to_string();
        self.drafts.push_back(Draft { id: id.clone(), channel: channel.to_owned(), payload });
        save(&self.to_bytes());
        Ok(id)
    }

    /// Takes back a message that is still [`Account::waiting`], so that it is never
    /// sent. Returns whether it was: false means it is no longer waiting, because the
    /// server has it or because it is listed by [`Account::not_sent`]. Save the state
    /// afterwards.
    ///
    /// Key hand-overs sealed along with it stay in the outbox. They are for every
    /// message that follows from the same ratchet, not for this one alone.
    pub fn cancel(&mut self, id: &str) -> bool {
        let before = self.unsent();
        self.drafts.retain(|draft| draft.id != id);
        self.outbox.retain(|queued| queued.id.as_deref() != Some(id));
        self.unsent() != before
    }

    /// Whether this device can send to a channel, as far as it knows.
    fn sendable(&self, channel: &str) -> Result<(), ClientError> {
        let held = self.channels.get(channel).ok_or(ClientError::UnknownChannel)?;
        if held.unlisted {
            return Err(ClientError::Invalid("the server no longer has this device in that channel"));
        }
        Ok(())
    }

    /// Seals something for everyone in a channel and puts it, and the key hand-overs
    /// that must go before it, at the end of the outbox. Save the state before any of
    /// it is posted: sealing moves keys on.
    fn seal(
        &mut self,
        keys: &dyn DeviceKeys,
        channel: &str,
        payload: &str,
        id: Option<String>,
    ) -> Result<(), ClientError> {
        self.sendable(channel)?;
        self.connect_members(keys, channel)?;
        let sealed = self.messenger.encrypt(channel, payload.as_bytes(), now())?;
        for (device, body) in sealed.shares {
            self.outbox.push_back(Outgoing {
                channel: channel.to_owned(),
                to: Some(device),
                body: b64(&body),
                id: None,
            });
        }
        self.outbox.push_back(Outgoing { channel: channel.to_owned(), to: None, body: b64(&sealed.message), id });
        Ok(())
    }

    /// Seals something of the engine's own for everyone in a channel and posts it.
    fn post(&mut self, keys: &dyn DeviceKeys, channel: &str, payload: Value, save: Save) -> Result<bool, ClientError> {
        self.seal(keys, channel, &payload.to_string(), None)?;
        save(&self.to_bytes());
        self.flush(keys, save)
    }

    /// Seals and posts whatever is waiting to go, oldest first. Returns whether nothing
    /// is left waiting.
    ///
    /// Something stops waiting in one of two ways only: the server takes it, or the
    /// server (or this device, when sealing it) refuses it in a way that cannot change
    /// ([`never`]). A message the app sent that is refused like that is listed by
    /// [`Account::not_sent`]. Anything else, a server that cannot be reached or one
    /// that answers with a fault of its own, leaves it and all that follows it where
    /// they are, in order, for the next attempt.
    ///
    /// `save` is called each time a message is sealed, before it is posted, so a crash
    /// at any point neither loses the message nor reuses a key.
    pub fn flush(&mut self, keys: &dyn DeviceKeys, save: Save) -> Result<bool, ClientError> {
        let mut changed = false;
        let stopped = loop {
            let Some(next) = self.outbox.front().cloned() else {
                // Nothing sealed is waiting, so the next message can be sealed.
                let Some(draft) = self.drafts.front().cloned() else { break None };
                // The channel may have gone, or gone out of reach, since the app sent this.
                let sealed = match self.sendable(&draft.channel) {
                    Ok(()) => self.seal(keys, &draft.channel, &draft.payload, Some(draft.id.clone())),
                    Err(_) => Err(ClientError::UnknownChannel),
                };
                match sealed {
                    Ok(()) => {}
                    Err(error) => match never(&error) {
                        Some(why) => self.failed.push(NotSent { id: draft.id, channel: draft.channel, why }),
                        None => break Some(error),
                    },
                }
                self.drafts.pop_front();
                save(&self.to_bytes());
                changed = false;
                continue;
            };
            let mut body = json!({ "body": next.body });
            if let Some(device) = &next.to {
                body["to"] = json!([device]);
            }
            match self.request(keys, Method::POST, &format!("/v1/channels/{}/messages", next.channel), Some(body)) {
                Ok(_) => {}
                Err(error) => match never(&error) {
                    // A key hand-over nobody will get (the member has gone, or this
                    // device has): start a new ratchet, so the next message hands keys
                    // over afresh.
                    Some(_) if next.to.is_some() => self.messenger.restart_sending(&next.channel),
                    Some(why) => {
                        if let Some(id) = next.id {
                            self.failed.push(NotSent { id, channel: next.channel, why });
                        }
                    }
                    None => break Some(error),
                },
            }
            self.outbox.pop_front();
            changed = true;
        };
        if changed {
            save(&self.to_bytes());
        }
        match stopped {
            // Nothing more can be done until the operator lets this device in.
            Some(ClientError::AwaitingApproval) => Err(ClientError::AwaitingApproval),
            _ => Ok(self.unsent() == 0),
        }
    }

    // ------------------------------------------------------------------ receiving

    /// Does everything due: finishes setting up, posts anything queued, brings channels
    /// up to date, and collects and opens the queue.
    ///
    /// Returns what is new, and with it every message opened earlier that the app has
    /// not yet said it has stored: store them, then call [`Account::stored`].
    ///
    /// Opening a message destroys the key for it, and acknowledging it lets the server
    /// wipe its copy. So an opened message goes straight into this account's state, and
    /// `save` is called with that state (the new keys and the messages together) before
    /// each batch is acknowledged. Whatever fails after that, here or in the app, the
    /// message is still held: [`Account::received`] hands it over again.
    pub fn sync(&mut self, keys: &dyn DeviceKeys, save: Save) -> Result<Vec<Event>, ClientError> {
        if !self.keys_published {
            self.publish_keys(keys)?;
            save(&self.to_bytes());
        }
        self.flush(keys, save)?;
        let mut events = Vec::new();
        if self.refresh(keys)? {
            events.push(Event::ChannelsChanged);
        }
        // Members whose keys for a channel this device turned out not to have.
        let mut lost: Vec<(String, String)> = Vec::new();

        loop {
            let reply = self.request(keys, Method::GET, "/v1/queue", None)?;
            let waiting = reply["messages"].as_array().cloned().unwrap_or_default();
            if waiting.is_empty() {
                break;
            }
            let mut refreshed = false;
            let mut ids = Vec::new();
            let mut renames = Vec::new();
            for message in &waiting {
                let (Some(id), Some(channel), Some(sender), Some(body)) = (
                    message["id"].as_str(),
                    message["channel"].as_str(),
                    message["sender"].as_str(),
                    message["body"].as_str().and_then(unb64),
                ) else {
                    continue;
                };
                ids.push(id.to_owned());
                let mut opened = self.messenger.decrypt(channel, sender, &body);
                // This device may simply be behind on who is in the channel.
                let behind = matches!(
                    opened,
                    Err(CryptoError::UnknownPeer(_) | CryptoError::NotAMember | CryptoError::UnknownChannel)
                );
                if behind && !refreshed {
                    refreshed = true;
                    if self.refresh(keys)? {
                        events.push(Event::ChannelsChanged);
                    }
                    opened = self.messenger.decrypt(channel, sender, &body);
                }
                match opened {
                    Ok(Incoming::Message(plaintext)) => {
                        let Ok(payload) = serde_json::from_slice::<Value>(&plaintext) else { continue };
                        // Kinds of message this version does not know are skipped.
                        match payload["t"].as_str() {
                            Some("text") => {
                                let event = Event::Message {
                                    id: random_id(),
                                    channel: channel.to_owned(),
                                    sender: sender.to_owned(),
                                    sender_name: self
                                        .channels
                                        .get(channel)
                                        .and_then(|c| c.name_of(sender))
                                        .map(str::to_owned),
                                    text: payload["body"].as_str().unwrap_or_default().to_owned(),
                                    sent: payload["at"].as_i64().unwrap_or(0),
                                };
                                self.inbox.push_back(Kept { queued: id.to_owned(), event });
                            }
                            // A member asking the owner for a new name in the channel.
                            Some("name") => {
                                if let Some(name) = payload["name"].as_str() {
                                    renames.push((channel.to_owned(), sender.to_owned(), name.to_owned()));
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(Incoming::KeysReceived | Incoming::KeysWanted) => {}
                    // Delivered twice (acknowledging was interrupted last time): it was
                    // opened then, and is in the inbox or already with the app.
                    Err(CryptoError::AlreadyOpened) => {}
                    Err(error) => {
                        // The sender's keys never arrived, or the private session they came
                        // over is out of step: ask for them again.
                        let keys_lost = matches!(error, CryptoError::UnknownSession)
                            || (body.first() == Some(&1) && matches!(error, CryptoError::CannotOpen));
                        if keys_lost {
                            lost.push((channel.to_owned(), sender.to_owned()));
                        }
                        // Only a message that cannot be read is worth telling the person about,
                        // and only once: it comes again if acknowledging it failed last time.
                        if body.first() == Some(&2) && !self.inbox.iter().any(|kept| kept.queued == id) {
                            let event = Event::Unreadable {
                                id: random_id(),
                                channel: channel.to_owned(),
                                sender: sender.to_owned(),
                            };
                            self.inbox.push_back(Kept { queued: id.to_owned(), event });
                        }
                    }
                }
            }
            // The new keys and the opened messages are stored together, before the
            // server is told it may wipe its copies.
            save(&self.to_bytes());
            self.request(keys, Method::POST, "/v1/queue/ack", Some(json!({ "ids": ids })))?;
            for (channel, device, name) in renames {
                // Only the owner's phone acts on these; a refusal is not worth stopping for.
                match self.rename_member(keys, &channel, &device, &name) {
                    Ok(true) => events.push(Event::ChannelsChanged),
                    Ok(false)
                    | Err(ClientError::NotOwner | ClientError::UnknownChannel | ClientError::Refused { .. }) => {}
                    Err(other) => return Err(other),
                }
            }
            if ids.is_empty() {
                break;
            }
        }
        lost.sort();
        lost.dedup();
        for (channel, sender) in lost {
            self.ask_for_keys(keys, &channel, &sender)?;
        }
        if self.unsent() > 0 {
            save(&self.to_bytes());
            self.flush(keys, save)?;
        }
        self.top_up_prekeys(keys, save)?;
        events.extend(self.received());
        Ok(events)
    }

    /// Asks a member to hand over their keys for a channel again, over a new private
    /// session, so that their later messages can be read. At most once a minute for
    /// each member and channel. What was already missed stays missed.
    fn ask_for_keys(&mut self, keys: &dyn DeviceKeys, channel: &str, sender: &str) -> Result<(), ClientError> {
        let (now, asked) = (now(), (channel.to_owned(), sender.to_owned()));
        if self.asked_keys.get(&asked).is_some_and(|at| now - at < ASK_AGAIN_SECONDS) {
            return Ok(());
        }
        let member = self.channels.get(channel).is_some_and(|held| held.name_of(sender).is_some());
        if !member || !self.messenger.knows_peer(sender) {
            return Ok(());
        }
        let path = format!("/v1/channels/{channel}/keys/claim");
        let reply = match self.request(keys, Method::POST, &path, Some(json!({ "devices": [sender] }))) {
            Ok(reply) => reply,
            Err(ClientError::Refused { .. }) => return Ok(()),
            Err(other) => return Err(other),
        };
        let Ok(prekey) = serde_json::from_value::<SignedKey>(reply["claimed"][0]["prekey"].clone()) else {
            return Ok(());
        };
        if self.messenger.start_session(sender, &prekey).is_err() {
            return Ok(());
        }
        let Ok(body) = self.messenger.ask_again(channel, sender) else { return Ok(()) };
        self.outbox.push_back(Outgoing {
            channel: channel.to_owned(),
            to: Some(sender.to_owned()),
            body: b64(&body),
            id: None,
        });
        self.asked_keys.insert(asked, now);
        Ok(())
    }

    /// Opens the connection over which the server says when to [`Account::sync`].
    pub fn open_live(&mut self, keys: &dyn DeviceKeys) -> Result<Live, ClientError> {
        let token = self.token(keys)?;
        Live::connect(&self.address, &token)
    }

    // ------------------------------------------------------------------ keeping state

    /// Everything this account holds. **Secret key material**: encrypt it before it
    /// touches a disk.
    pub fn to_bytes(&self) -> Vec<u8> {
        let saved = Saved {
            v: 1,
            address: self.address.clone(),
            device: self.device.clone(),
            server_id: self.server_id.clone(),
            operator: self.operator,
            admin: self.admin,
            may_create: self.may_create,
            keys_published: self.keys_published,
            messenger: b64(&self.messenger.to_bytes()),
            channels: self.channels.values().cloned().collect(),
            asked: self.asked.clone(),
            invites: self.invites.clone(),
            drafts: self.drafts.iter().cloned().collect(),
            failed: self.failed.clone(),
            outbox: self.outbox.iter().cloned().collect(),
            inbox: self.inbox.iter().cloned().collect(),
            fallback_made: self.fallback_made,
            fallback_waiting: self.fallback_waiting.clone(),
        };
        serde_json::to_vec(&saved).expect("plain data")
    }

    /// Restores an account from [`Account::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Account, ClientError> {
        let saved: Saved = serde_json::from_slice(bytes).map_err(|_| ClientError::BadState)?;
        if saved.v != 1 {
            return Err(ClientError::BadState);
        }
        let messenger = unb64(&saved.messenger).ok_or(ClientError::BadState)?;
        Ok(Account {
            api: Api::new(&saved.address)?,
            address: saved.address,
            device: saved.device,
            server_id: saved.server_id,
            operator: saved.operator,
            admin: saved.admin,
            may_create: saved.may_create,
            keys_published: saved.keys_published,
            session: None,
            messenger: Messenger::from_bytes(&messenger).map_err(|_| ClientError::BadState)?,
            channels: saved.channels.into_iter().map(|channel| (channel.id.clone(), channel)).collect(),
            asked: saved.asked,
            invites: saved.invites,
            drafts: saved.drafts.into_iter().collect(),
            failed: saved.failed,
            outbox: saved.outbox.into_iter().collect(),
            inbox: saved.inbox.into_iter().collect(),
            asked_keys: HashMap::new(),
            fallback_made: saved.fallback_made,
            fallback_waiting: saved.fallback_waiting,
        })
    }
}
