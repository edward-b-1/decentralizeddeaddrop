# Decentralized Dead Drop: protocol design

*Secure communication systems.*

**Status:** Design agreed 2026-11-26. The server and the message encryption are built
(§13); the app is not. Open decisions are listed in §12.

Decentralized Dead Drop ("Dead Drop" below) is a text messenger where every community runs its own server. The server is a
dead drop: it holds sealed messages only until they have been collected, and can never
read them. Audio, pictures and video come later (§11).

Much of the identity and membership design comes from Pocket Radio (`docs/NETWORKING.md`
in that repo). The message encryption does not; §6 explains why.

---

## 1. The pieces

| Piece | Job |
|---|---|
| **App** (Android) | Holds the keys, encrypts and decrypts, stores message history (encrypted on the phone). Can be connected to several servers at once. |
| **Server** (`deaddropd`) | One program plus one SQLite file. Registers devices, stores channel records and membership, queues sealed messages until delivered. Run by whoever wants one. |
| **Website** (`decentralizeddeaddrop.com`) | Information only. No user data ever goes to it. Apps never contact it. |

There is no central service of ours. Servers do not talk to each other. A person who is on
two servers has two unrelated identities (§4).

## 2. Adding a server

A server is added by **address + port + a way in** (§3). The address is an IP address or a
hostname, whichever the operator set up.

**Knowing it is the right server.** Every connection is TLS 1.3. The server has a
private key, and its **fingerprint** is the SHA-256 of the matching public key, written
as 52 base32 characters (shown in groups of four). The fingerprint travels in every
invite link and QR code.

- A phone that has the fingerprint accepts **exactly the server that holds that key**.
  It does not consult a certificate authority, and ignores the name and dates in the
  certificate. So it works the same for an IP address and for a hostname.
- The fingerprint is of the key, not the certificate. Renewing a certificate does not
  change it; only a new key does.
- Typed by hand with no fingerprint, the app shows the server's fingerprint to compare
  on first connection and remembers it afterwards. A later change is a loud warning,
  never silent.

**The server's key.** On first start the server makes its own key and a self-signed
certificate and keeps them beside the database (`deaddrop.key.pem`, `deaddrop.cert.pem`).
An operator with a hostname and a certificate from an authority can supply those files
instead (`--tls-cert`, `--tls-key`); the fingerprint works the same way.

- **The key file is the server's identity.** Anyone who copies it can pose as the server
  to phones (they still could not read messages, §3.1). Keep it private and backed up.
- **If the key is lost,** the server cannot be recognised any more. The server will not
  quietly make a new one: every member would have to add the server again from a new
  link, so that is the operator's decision (delete the certificate file to start afresh).
- If only the certificate file is lost, the server remakes it from the key and nothing
  changes for anyone.

Links (also the QR content) are handled by the app itself, never by a website:

```
deaddrop://HOST:PORT/#fp=<fingerprint>[&t=<server token>][&c=<channel>&o=<owner>&ct=<channel token>&cs=<secret>]
```

- `fp`: the server's fingerprint.
- `t`: a token that lets a new device onto the server (made by the operator).
- `c`, `o`, `ct`, `cs`: an invite to a channel (made by its owner): the channel's ID,
  the owner's device ID, a token that lets the holder ask to join, and a secret. The
  owner's ID is what lets the joiner check that the channel the server shows is the one
  they were invited to (§3.1). The secret is what lets the owner's phone check that a
  request to join comes from someone holding this invite (§5).

The link itself is never sent in a request. The two tokens are what a phone shows the
server. The secret is never shown to it.

## 3. Ways in (server authentication)

The operator chooses which of these the server accepts. They gate **registering a device**;
after that the device proves itself by signing a challenge with its key (as Pocket Radio).

| Method | How it works | Good for |
|---|---|---|
| **Open** | Anyone who can reach the server may register. | Private networks, testing |
| **Server password** | One shared password (server keeps only an Argon2id hash). Wrong guesses are limited per network address. | Small trusted groups |
| **Invite token** | Operator creates tokens: single-use or limited-use, with an expiry. Carried in the invite link. | The normal case |
| **Approval** | The device registers as pending; the operator sees its ID and approves it. | Strict servers |

Methods can be combined (e.g. invite token *and* approval).

**The operator.** Nobody runs a new server until a one-time **operator token** is made on
the machine it runs on (`deaddropd operator-token`). The first device to present it
becomes an operator and manages the server from the app. The token is shown on the
terminal of whoever made it and is never written to the server's log (changed 3 December
2026: the first start used to print one, which a service's log then kept). A new token
can be made at any time the same way,
and the next device to use it becomes an operator too: a new device by registering with
it, or a device already on the server by presenting it once signed in
(`POST /v1/operator/claim`). The second keeps its identity, the channels it owns and its
place in the others, which joining afresh would not; this is how a second phone takes
over when the operator's is lost. Either way the token is spent. So who runs a server is
decided by whoever has the machine, who could read and change its database anyway.
Nothing in the app makes an operator without a token from the machine: a stolen,
unlocked operator's phone cannot make another.

Only an operator token does anything when presented that way. An invite to the server is
refused and stays unused. A phone shows the token only to the server whose fingerprint
is in the same link, since any other server could use it there.

**Server admins.** An operator can make any device on the server a **server admin**, and
take that away again, from the app. The two roles on a server are:

| | Operator | Server admin |
|---|---|---|
| Make invites to the server, approve waiting devices | yes | yes |
| See the devices on the server (IDs only), remove one | yes | yes, except an operator or another server admin |
| Create channels | yes | yes |
| Choose the ways in, set the server password | yes | no |
| Say whether anyone may create channels | yes | no |
| Make or unmake a server admin | yes | no |

**Who may create channels.** By default only operators and server admins. An operator can
switch on "anyone can create channels" instead. Whoever creates a channel owns it and is
a member of it, so with the default an operator who wants a channel they are not in
appoints a server admin to create it.

These roles are the server's own bookkeeping. A phone has only the server's word for
them, asks for that word each time it collects (`me` in `GET /v1/channels`), and uses it
for nothing but which controls to show. Being told what it is when it registers is not
relied on: that answer can be lost on the way.

Being allowed onto a server grants nothing inside it, and running a server grants nothing
inside a channel. Channels have their own gate, and their own owner and admins (§5).

### 3.1 Someone in the middle, or a fake server

Two separate layers protect two different things:

- **Message contents** are sealed on the sending phone and opened only on members' phones
  (§6). Nothing on the path, and not the server itself, can read or alter them. This holds
  even if the connection to the server is intercepted or the server is replaced.
- **The connection to the server** (TLS, checked by certificate or by fingerprint as in §2)
  protects what is *around* the messages: the way-in secret (password or token), device
  IDs, and which channels a device uses. It also stops a fake server from being accepted.

An attacker who takes over the server's IP address (through the network, the hosting
company, or because the operator gave the address up and someone else was assigned it)
does not have the server's private key. They can show the real server's certificate,
which is public, but cannot complete the connection without the key, so the app refuses.
A fingerprint is stricter than a normal certificate here: a certificate authority will
issue a certificate to whoever controls the address at that moment.

What remains, and how it is closed:
- **First contact with a hand-typed address** has no fingerprint to check against. The app
  shows it and asks for confirmation; invite links and QR codes avoid the problem.
- **A fake or hostile server handing out the wrong keys for a channel's members.** Channel
  invites carry the **owner's key fingerprint**, the member list must be signed by that
  owner (§5), and members can compare safety numbers (§4).
- **Blocking.** Anyone in the middle can stop messages getting through. Nothing prevents
  that; the app shows messages as undelivered.

## 4. Identity and keys

- No phone number, email or account password. **The device's keys are the account.**
- **A fresh identity per server**, so two servers cannot tell that the same phone uses both.
- Per identity, as in Pocket Radio: a **signing key** (ECDSA P-256) and an **agreement key**
  (ECDH P-256), both in the Android Keystore; the signing key vouches for the agreement key.
  Device ID = short hash of the signing public key.
- Display names are labels chosen per channel, not identities.
- **Safety numbers:** two people can compare thirty digits (or scan a QR code of them)
  derived from their two device IDs, to confirm nobody is in the middle. A device ID is a
  hash of the device's signing key and every other key it uses is signed with that, so
  matching numbers mean each phone holds the other's real keys. This is what catches a
  server that slips a device of its own into a join request in someone else's name.

## 5. Channels

A channel is a group chat on one server. A two-person conversation is a channel with two
members; there is no separate one-to-one mechanism.

As in Pocket Radio:
- The creator is the **owner**. The owner's device signs the **channel record** (name,
  maximum message age §7, a version that only goes up).
- Joining needs an invite (link or QR) from the owner. The joiner then *asks* to join,
  and the owner lets them in. Nobody is put in a channel without asking.
- **The server cannot choose who is let in.** An invite holds a secret that the owner's
  phone makes and remembers and that never goes to the server. The joiner's phone puts a
  *stamp* on its request: HMAC-SHA256, keyed with that secret, over the channel, its own
  device ID and the name it asks for. The owner's phone shows, and will sign into the
  roster, only a request whose stamp checks out against an invite it made, and declines
  the rest. So the server cannot put another device or another name in a joiner's
  place, nor make a request up. An invite stops counting once it has let in as many
  devices as it was made for, so a request that was answered cannot be played again.
  Whoever holds an invite can use it, so an invite is as private as the way it was sent.
- **Admins.** The owner can make members **admins** of the channel, and take that away.
  The admins are listed, by device ID, in the channel record, which only the owner
  signs: so nobody else can make one, the server included.

  | | Owner | Admin | Member |
  |---|---|---|---|
  | Send and read | yes | yes | yes |
  | Make invites, let people in | yes | yes | no |
  | Remove a member | yes | yes, except the owner or an admin | no |
  | Make or unmake an admin | yes | no | no |
  | Rename, set the maximum message age | yes | no | no |
  | Delete the channel | yes | no | no |

- The owner and the admins add and remove members, by signing the roster (below). A
  roster says who signed it. A phone believes one only if it is signed by the owner, or
  by an admin named in the owner's channel record, and only if it lists the owner and
  every admin. That last rule is what keeps an admin from signing out the owner or
  another admin: the owner does it, by signing a record that no longer names them and a
  roster without them, which the server puts in force together.
- A phone is given the channel record and the roster in one answer, with the key the
  roster was signed with, because each is checked against the other.
- Each invite belongs to whoever made it: its secret is on their phone alone, so they
  are the only one who can check a request made with it. The server shows a request to
  join to the maker of the invite it came with, and to nobody else. When someone stops
  being an admin their invites stop working, and anyone still asking with one is no
  longer asking.
- Lost owner phone = the channel's name, maximum message age and admins can no longer
  change, and it cannot be deleted. Its admins can still let people in and remove them.
  Members can leave. If the owner's *device* is removed from the server, the channel is
  deleted with it, as before.
- **What making someone an admin costs.** An admin decides who can read the channel
  from then on, exactly as the owner does. Taking the role away is honoured by an honest
  server at once. A dishonest server working with a former admin could go on showing an
  old channel record that still names them, with rosters they sign, to a phone that has
  not yet seen the newer record: that phone would then encrypt to whoever the former
  admin lists, and could be shown a "removal" they signed. A phone that has seen the
  newer record never accepts the older one. With a single owner this cannot arise.
- With more than one person able to sign, two rosters could be signed under the same
  version at the same moment. The server takes the first and refuses the second. A phone
  refuses a roster (or record) that differs from the one it holds under the same
  version, so a server cannot move one phone from one to the other. A server could still
  show two phones two different lists, each properly signed.

Changed from Pocket Radio: instead of one signed pass per member, the owner or an admin
signs the **whole member list** (the *roster*: device IDs and names, who signed it, and a
version that only goes up). Every change of membership is a new roster. Phones never
accept an older one.
- The server cannot add a member: it cannot sign a roster.
- The server cannot keep a removed member either. With separate passes it could have gone
  on presenting a removed member's old, still validly signed pass.
- A device ID is a hash of the device's signing key, so the roster also pins every
  member's key. Names are unique within a channel, whatever the capitals.
- A member's name in a channel is part of the roster. A member who wants a new name
  sends the request as an ordinary sealed message of its own kind; the owner's phone, on
  collecting it, signs a roster with the new name if it is free. The server sees a
  message like any other.
- **The server cannot get a member dropped.** A member who leaves signs a short record
  saying so (a *leave*: the channel, their device ID, and the roster version they held),
  with the same signing key their device ID is the hash of. The server stops delivering
  to them at once, keeps the leave, and hands it to the others. The owner's phone, or an
  admin's, checks it and signs a roster without them the next time it is in touch
  (whichever looks first; an admin who leaves waits for the owner's). That is the only
  thing that makes a phone sign anyone out unasked.
- What the server merely *says* (that someone has left, or that their device no longer
  exists) is shown and is never signed for. Phones stop sending to such a member, which
  costs nothing: a server could withhold delivery anyway. The member stays in the roster
  until the owner or an admin removes them by hand, and is back as they were if the
  server's story changes. A phone from version 0.1.1 or earlier signs no leave, so its leaving is of
  this kind.
- Each roster entry records the roster version that let that member in. A leave signed
  before then is ignored, so a server cannot keep the leave of someone who left and came
  back and play it again.
- Taking a server off a phone deletes the device there, so nothing goes on waiting for a
  phone that will never collect it; the channels that device owned go with it. For every
  other channel it was in, it hands over a signed leave on the way out, which the server
  keeps (with the signing key needed to check it) until the owner's roster drops the
  member.
- A device the operator removes signs nothing, so to a channel's owner it is "no longer
  on this server": theirs to remove from the roster, or not.
- **The server cannot make a phone give up a channel.** A phone forgets a channel, and
  destroys its keys for it, only on a signature: a roster newer than the one it holds
  that does not list it (the owner or an admin removed it), or a short record the owner
  signs when deleting the channel (a *closed*: the channel's ID). The server keeps the
  one or the other for each phone concerned and shows it with that phone's list of
  channels. With a roster come the key it was signed with and the owner's channel
  record, which must be no older than the one the phone holds and is what says whether
  that signer is an admin. The phone checks it all against the owner it already knows,
  then tells the server it has seen it, and the server deletes its copy. Uncollected, a copy is
  deleted after 30 days. When a channel is deleted, any roster kept this way for it is
  replaced by the closed record, so no member list outlives its channel.
- A channel the server simply stops showing a phone, with no such proof, is kept on that
  phone, keys and history, marked as no longer on the server. Nothing can be sent or
  received there. It carries on if the server shows it again, and it is for the person
  holding the phone to remove it. This is what a phone sees when the owner deleted the
  channel with version 0.1.1 or earlier, when the operator removed the owner's device,
  or when the phone was away for longer than the proof was kept.
- An owner taking a server off their phone signs a closed record for each channel they
  own, for the same reason a member signs leaves.
- **A check that fails costs only what it is about.** If a channel's record or roster
  fails (not signed by the owner or an admin, or older than one the phone has seen), the phone
  leaves that channel as it last verified it, goes on using it so, notes why for the
  person holding it, and looks again at each collection. Its other channels are brought
  up to date and its queue is collected as usual. If one member's messaging keys fail
  (not the keys the phone first saw for that member, or not signed by that member's
  device), that is about that member alone: the phone starts a new sending ratchet,
  hands it to everyone else, sends that member nothing, and cannot open what they send,
  until the keys check out again or the owner removes them. Any member can publish keys
  of their own that fail, so it must cost nobody but them.

## 6. Message encryption

### Why not Pocket Radio's scheme as it is

Pocket Radio gives a channel **one shared key per epoch**, wrapped for each member's device,
replaced only when someone is removed. That suits live voice. For messages it has a
weakness: anyone who copies the sealed traffic and later obtains that one key (from any
member's phone) can read **every message of that epoch**, past and future.

### The design: per-sender ratchets, handed over through private sessions

This is the design Signal uses for groups, and the one Matrix uses. It is implemented
with **vodozemac**, the Matrix project's library (why: §6.1), in `crates/crypto`.

1. **Messaging keys.** Besides its two hardware keys (§4), each device has a pair of
   everyday messaging keys (Curve25519 and Ed25519). The device **signs them with its
   hardware signing key** and publishes the signed record. So the chain of trust is:
   owner's signature on the roster → device ID → hardware signing key (the ID is its
   hash) → messaging keys. Every phone checks every link itself.
2. **Prekeys.** A device leaves a stock of signed, single-use public keys on the server
   so others can start a private session with it while it is offline, plus one
   "fallback" for when the stock has run out. The server hands each one-time prekey out
   once and deletes it.
3. **Private sessions** between two devices (the Double Ratchet; "Olm" in vodozemac).
   Keys move forward with every message and are deleted after use.
4. **Sending ratchets** (per-sender group ratchets; "Megolm"). Each device has its own
   per channel. Every message uses the next key and the used key is destroyed. A device
   hands the current position of its ratchet to each other member **through the private
   sessions**; those hand-overs are small messages in the same queue, addressed to one
   member.
5. **A message** is encrypted once with the sender's ratchet and signed with a key that
   belongs to that ratchet, so members cannot impersonate each other. The server stores
   one sealed copy however many members there are.
6. **A sending ratchet is replaced** whenever the roster changes, and otherwise every 100
   messages or 7 days. The new one is handed only to the members in the roster at that
   moment, so a removed member gets nothing, and a new member gets nothing older.
7. **Receiving ratchets are wound forward** past each message once it has been opened.
   Neither that message nor anything earlier from that sender can be opened again, even
   by someone who later takes the phone and its stored data.
8. **Padding:** messages are padded to fixed size steps (256 bytes, then doubling), so
   every short text looks the same size.

What this gives beyond Pocket Radio's scheme:
- **Forward secrecy:** a phone seized today cannot open messages captured earlier.
- **Limited damage from a leak:** a copied ratchet reads only until it is next replaced.

What stays the same: device keys as identity, owner-signed membership, the server never
holding anything it can open.

What a phone does with what the server tells it: nothing on trust. Which channel a
message is in and who sent it are the server's claims; a message only opens with keys
that the real sender handed over for that channel.

Limits to know about:
- **A member who has not yet fetched a new roster** keeps using their old sending ratchet
  until they do, and a removed member holds that ratchet. The server stops delivering to
  a removed member at once, so they would also need the server's help to read on.
- **A hand-over that expires from the queue** before its recipient collects it leaves
  that sender's messages unreadable for that recipient. The recipient's phone notices (a
  message arrives that it has no keys for), starts a new private session with the sender
  and asks over it for the hand-over again; the sender's next message then carries it.
  The same repairs a private session that has gone out of step. What was missed stays
  missed: the ratchet is handed over at the position it has reached, never an earlier one.
  A phone asks at most once a minute for each sender and channel, and only members are
  ever handed anything.
- **Messages from one sender must be opened in the order sent** (the queue delivers them
  in order). One that turns up after a later one has been opened cannot be opened.
- **A session started with the fallback prekey** has no single-use key in it. Every such
  session with a device rests on the same fallback, so someone who later takes that
  device's keys, while the fallback's private half is still on it, could open the first
  messages of those sessions (which carry sending ratchets) if they had kept them. Two
  things keep this small (added 4 December 2026):
  - *One member cannot use up another's one-time prekeys.* The server hands any one
    device at most five of another device's one-time prekeys in a day. After that it
    hands that device the fallback, so it can still start a session, and leaves the
    stock for everyone else. An honest device needs one to start a session and one each
    time it asks for a hand-over again, so it is seldom past five. The count is held
    in the server's memory only, is forgotten after a day, and is never logged. A phone
    uploads more one-time prekeys whenever it finds fewer than half its stock left.
  - *The fallback is replaced when it is a week old.* At the first sync after that, the
    phone makes a new one and uploads it in place of the old. It keeps the old one's
    private half until the replacement after that, so that a session someone started
    just before the change still opens, and then destroys it. So on a phone that is in
    use a fallback's private half exists for about two weeks, where it used to exist
    for as long as the phone did. A phone that is switched off replaces nothing until
    it is next on.

  A server that withholds one-time prekeys can still make every session start from the
  fallback. The weekly replacement bounds that too; nothing a phone can do prevents it.
- **Lost phone, lost history,** as before. And a device's own sent messages are kept by
  the app; they cannot be re-opened from the wire.

### 6.1 Why vodozemac (the trial, 2026-11-26)

| Option | Finding |
|---|---|
| **Write it ourselves** on standard primitives | Possible, but it would be new, unreviewed code doing the most delicate job in the system. |
| **Signal's library** (libsignal) | AGPL licence. Signal states that use outside Signal is unsupported and that its interfaces change without notice. It is not published as a Rust package, and it depends on Signal's own forks of other libraries. |
| **MLS** (RFC 9420, OpenMLS) | Audited (2026) and MIT licensed, but every member must process every change to the group, in order. A queue that deletes undelivered messages at a maximum age breaks that: a phone that was off for longer would fall out of the group. |
| **vodozemac** (chosen) | Apache 2.0, pure Rust, published, actively maintained. Exactly the design above. Independently audited (Least Authority, 2022) and used by Matrix clients. |

Known points about vodozemac, so nobody is surprised later:
- A researcher reported weaknesses in February 2026. The significant one (a missing check
  on key-exchange results) was fixed in version 0.10.0; this project uses 0.11.2.
- Private-session messages carry a shortened (64-bit) authentication tag in the one
  session version Matrix has specified. The full-length variant is still marked
  experimental upstream and is not used here. Channel messages are also signed.
- vodozemac's own password-style encryption of stored state is not used. Stored state is
  handed to the app as bytes, to be encrypted with a key the phone's secure hardware
  protects.
- The audit covers vodozemac, not this project. **Decentralized Dead Drop itself has had
  no independent review.**

## 7. The delivery queue

1. A device sends a sealed message for a channel.
2. The server stores **one sealed copy** and a **pending mark for each other member device**.
3. Each recipient device receives it over its open connection, saves it, and **acknowledges**.
   The server removes that device's pending mark.
4. **When no pending marks remain, the sealed copy is wiped at once** (SQLite secure delete,
   so the bytes are overwritten, not just unlinked).
5. **Maximum message age:** a message that has been in the queue for the channel's maximum
   message age is wiped, whoever has not yet collected it.

A message leaves the queue in exactly these two ways: delivered to all recipients, or
maximum message age reached.

**What "saves it" means in step 3.** Opening a message destroys the key that opens it, and
the acknowledgement lets the server wipe its copy, so from then on the opened message on
the device is the only copy anywhere. A device must therefore store the opened message
and its new keys *in one write*, before it acknowledges. The client engine keeps opened
messages in its own saved state for this, each under a random ID. It goes on handing a
message to the app until the app says that ID is in its message history; the app keeps
the ID with the message, so one handed over twice is stored once. A crash or a lost
connection at any point leaves the message in at least one place the device still has.
(Up to version 0.1.1 the app stored a message only after it had been acknowledged, and a
failure in between lost it for good.)

**Maximum message age is a per-channel setting** (decided 2026-11-26). The channel owner
sets it; it is part of the signed channel record, so every member's phone can show it and
the server cannot quietly change it.

Consequences, by design:
- **The server has no history.** A new member, or a new phone, sees nothing from before.
- **A lost phone loses its messages.** No cloud backup.
- **No delivery reports and no read receipts** (decided 2026-11-26). A sender is not told
  when, or whether, anyone collected a message. The server keeps nothing about a message
  once it is wiped.
- "Wiped" means the row is overwritten with zeros in the database and the database's log
  is folded away at once; a test searches the files for the bytes. What the disk hardware
  keeps underneath (SSDs remap blocks) is outside the server's control, which is one more
  reason the server only ever holds sealed data.

The queue also carries the small protocol messages of §6 (sender-key shares), under the
same rules.

## 8. What the server can and cannot do

| A compromised or hostile server could… | …but not |
|---|---|
| Refuse service; drop or delay messages | Read any message (never holds a key) |
| See which device IDs are in which channel, and when they send | Forge a message from a member (signatures) |
| See message sizes (padded) and connection addresses | Add a member other phones accept, or keep a removed one (the roster is signed by the owner or an admin) |
| Say that a member has left, or that a phone is no longer in a channel | Get anyone's phone to drop that member, or that phone to destroy its keys (both need a signature the server cannot make) |
| Say who its operators and server admins are, and who may create channels | Make anyone the owner or an admin of a channel (the owner signs both) |
| Keep sealed copies it claims to have wiped | Open them later, even with a seized phone (forward secrecy) |

Logging follows Pocket Radio's rule: nothing that identifies a user or device is logged
(no IDs, addresses, tokens or channel names).

Two exceptions, both so that a firewall tool can ban the caller:

- Decided 2026-11-26: to stop someone guessing the server password, the server counts
  **wrong** password attempts per network address for ten minutes, and logs each one
  with the address. Someone who knows the password is never recorded, and neither is
  anyone using another way in.
- Added 2026-12-01: a request for a path the server has never had is logged with the
  address, when the path is outside `/v1/` and is not `/` or `/favicon.ico`. That is a
  scanner looking for some other program. A phone asks for nothing outside `/v1/`,
  whatever its version, so no phone is recorded; nor is someone who opens the server's
  address in a browser. The path itself is not written.

## 9. Receiving messages in the background

Version 1: while switched on, the app keeps one connection open to each of its servers
(a foreground service, like Pocket Radio's radio service). Nothing goes through Google.
This costs some battery, more with many servers. A content-free wake-up through a push
service can be offered later as an opt-in.

As built: the service starts when there is a server to connect to and again after the
phone restarts, and can be switched off in Settings. A notification for a new message
says only that there is one, unless the person chooses to have the channel, sender and
text shown; on a locked phone it never shows more than that there is one. When a server
cannot be reached the app waits longer between tries, up to a minute.

## 10. On the phone

- Message history is one database, encrypted as a whole (SQLCipher), so the file shows
  nothing without its key: not the messages, who wrote them, when, or how many there
  are. The database has its own random key, stored sealed by a Keystore key and held in
  the app's memory only while the app runs. Deleted rows are overwritten.
- Engine state (keys and ratchets) is a file per server, sealed directly by the Keystore key.
- Later: disappearing messages (a timer per channel), screen lock for the app.

## 11. Later: audio, pictures, video

- **Attachments:** encrypted on the phone with a one-off key, uploaded in chunks, the key
  sent inside a normal message. Same queue rules: wiped when every member has fetched it or
  the maximum message age passes. Operators set a size limit.
- **Live calls:** a separate project (as Pocket Radio did with LiveKit).

## 12. Open decisions

1. **Server language: Rust** (proposed). One Rust "core" library holds the whole protocol
   and is used by the server's test client *and* by the Android app, so there is one
   implementation instead of matching Kotlin and Go versions. Needs the Android NDK and
   Rust's Android targets installed on this PC.
2. ~~Encryption~~ **Decided 2026-11-26: §6 as proposed** (Signal's design: Pocket Radio's
   membership plus keys that roll forward with every message).
3. ~~Build it ourselves, Signal's library, or MLS?~~ **Decided 2026-11-26:** none of the
   three; vodozemac (§6.1).
4. ~~Queue age~~ **Decided 2026-11-26:** maximum message age is a per-channel setting (§7).
5. ~~Display name~~ **Decided 2026-11-26:** "Decentralized Dead Drop", tag line "Secure
   communication systems."

## 13. What is built (2026-11-26)

`crates/core` (shared formats) and `crates/server` (`deaddropd`), in Rust. See
`crates/server/README.md` for the API.

Built and tested: the four ways in, operators and server admins (§3), sign-in by signed
challenge, channel records, channel admins, invites, join requests and rosters (§5), messaging keys, prekeys and the
message encryption (§6, `crates/crypto`), the delivery queue with both ways out (§7), live
delivery over a WebSocket, TLS 1.3 with the server fingerprint (§2, `crates/tls`), and
logging that holds no identifiers except for wrong server passwords. End-to-end tests run whole clients through the server, including a server
that swaps keys and a removed member handed every sealed message.

The **client engine** (`crates/client`) does everything an app does apart from drawing
screens and holding the hardware keys: joining a server from a link, signing in, channels,
invites, sending, receiving, and saving its state. It checks every claim a server makes.
Sealed messages are stored before they are posted. A received message is stored, with
the keys as they stand after opening it, before it is acknowledged, and is kept until the
app says it has it (§7). So a crash loses nothing and never reuses a key; a message written with no
signal goes when the server is next reached. A command-line client, `deaddrop`, is built
on it.

The **Android app** (`android/`, with the bridge in `crates/ffi`): adding a server by QR
code, link or typed address (with the fingerprint check of §2), channels, conversations,
invites as links and QR codes, join requests, members, names, safety numbers, maximum
message age, the operator's controls and device list, and receiving in the background
with notifications (§9). Each server gets its own identity in the Android Keystore;
engine state is stored encrypted with a Keystore key, and message history in an
encrypted database (§10). The screens
have been driven on an emulator against real servers, with the command-line client as
the other people. Version 0.1.0 has also run on one real phone, as the operator of a
real server (27 November 2026). **Two real phones in one channel is still untried.**

**Running a server:** a container, a compose file, a systemd unit and a set-up script are
in `deploy/` (`docs/DEPLOYMENT.md`). The container has been built and run. The systemd
unit runs a real server, and fail2ban there reads and matches the server's lines; an
actual ban has not been triggered.

Not built yet (`docs/TODO.md` has the full list):
- Disappearing messages and an app lock (§10).
- Store graphics.
- Everything in §11.

Decided against (27 November 2026): blocking a person and reporting. Servers are private
and run by the people who use them; a member can leave a channel and an owner can remove
a member.
