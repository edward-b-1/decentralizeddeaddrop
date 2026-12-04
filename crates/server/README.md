# deaddropd

The Decentralized Dead Drop server: one program and one SQLite file. Design:
`docs/PROTOCOL.md`.

## Running

```
deaddropd [serve] [OPTIONS]
deaddropd fingerprint [--db FILE] [--tls-cert FILE --tls-key FILE]
deaddropd operator-token [--db FILE] [--public HOST:PORT]

--db FILE               Database file                      [default: deaddrop.db]
--listen ADDRESS:PORT   Where to listen                    [default: 127.0.0.1:7443]
--public HOST:PORT      The address phones use, to print ready-made links
--tls-cert FILE         Certificate (PEM) from a certificate authority, with
--tls-key FILE          its private key (PEM)
--no-tls                Plain HTTP (development, or behind a local TLS proxy)
```

At each start the server prints its **fingerprint**, which phones use to recognise it.

Nobody runs a new server until a device uses a one-time **operator token**.
`operator-token` makes one and prints it; with `--public` it also prints a ready-made
`deaddrop://` link holding the token and the fingerprint, and the same link as a QR code
drawn in the terminal, to scan with the app. The first device to use it runs the server.
The command is for a server that has been started: it refuses a `--db` that does not
exist.

Until it is used, the token is the credential for running the server, so it is shown
only on a terminal:
- A server that nobody runs yet, started in a terminal, makes a token itself and prints
  it with the link and QR code.
- Started with its output going anywhere else (under systemd or Docker, where the output
  is a log that is kept), it makes no token. It prints the `operator-token` command to
  run instead, at each start until a device runs the server.
- A start never replaces a token that is waiting to be used, unless it shows a new one.

`operator-token` also issues a token later, for a lost operator phone or a second
operator, replacing any unused one. A new phone joins with it. A phone already on the
server opens the same link or scans the same code, and becomes an operator while keeping
its channels.
`fingerprint` prints the fingerprint again.

By default the server listens on this computer only. To be reachable, give it an address
such as `--listen 0.0.0.0:7443` and open that port in the firewall.

## TLS and the fingerprint

Every connection is TLS 1.3. Design: `docs/PROTOCOL.md` section 2.

- With no options, the server makes its own key (`deaddrop.key.pem`) and self-signed
  certificate (`deaddrop.cert.pem`) beside the database on first start. No hostname or
  certificate authority is needed.
- The **fingerprint** is the SHA-256 of the server's public key, in base32. To check it
  independently:

  ```
  openssl x509 -in deaddrop.cert.pem -pubkey -noout | openssl pkey -pubin -outform der | sha256sum
  ```

  (that prints the same hash in hexadecimal).
- **Back up the key file and keep it private.** It is the server's identity. If it is
  lost, phones can no longer recognise the server and every member must add it again
  from a new link. The server never replaces a missing key on its own; a missing
  certificate is simply remade from the key.
- With `--tls-cert` and `--tls-key` the server uses your own certificate and key, for
  example from Let's Encrypt. Phones still go by the fingerprint, which stays the same
  across renewals as long as the key is kept.
- `crates/tls` holds the fingerprint code and the check a phone makes
  (`pinned_client_config`).

## Logs

One line per request: method, route *pattern*, status, milliseconds. Never a device ID,
channel ID, name, address, token or query string. Successful queue traffic is not logged
at all. Database errors are logged as the words "database error" in release builds.

```
GET /v1/channels/{channel} 401 0ms
```

### The two exceptions

Two things are logged with the time (UTC) and the address they came from, so that a
firewall tool can ban the caller.

**A wrong server password:**

```
2026-11-26T18:20:05Z password-failure from=203.0.113.7
2026-11-26T18:20:09Z password-refused from=203.0.113.7
```

- `password-failure`: the password was wrong.
- `password-refused`: the attempt was turned away unchecked, because that address had
  already sent ten wrong passwords in ten minutes.

Someone who knows the password does not appear, nor does anyone using an invite or any
other way in.

**A request for a path this server has never had**, which is what a scanner looking for
some other program sends:

```
2026-12-01T14:02:11Z no-such-route from=203.0.113.7
```

Only a path outside `/v1/` counts, and not `/` or `/favicon.ico`. The app asks for
nothing outside `/v1/`, so nobody using it appears, even with an app newer than the
server that asks for routes the server lacks. Someone who merely opens the server's
address in a browser does not appear either. The path asked for is not written.

A caller who never completes a TLS 1.3 connection, or does not speak HTTP, reaches
nothing that logs and is not recorded at all.

Nothing else is ever logged with an address.

Example fail2ban files for both lines are in `deploy/fail2ban/`. `docs/DEPLOYMENT.md` covers running the server on a machine of your own.

## API (version 1)

JSON over HTTP. Everything except the first four routes needs
`Authorization: Bearer <session token>` from an approved device.

Keys and signatures are standard base64 of DER (P-256 SubjectPublicKeyInfo; ECDSA over
SHA-256). IDs and tokens are lowercase base32. A *signed record* is
`{"record": "<the JSON text that was signed>", "signature": "<base64>"}`; the signature
covers `<context>\n<record>` where the context is `deaddrop/channel/v1` or
`deaddrop/roster/v1` (`crates/core/src/records.rs`).

### Getting in

| Method | Path | Who | Purpose |
|---|---|---|---|
| GET | `/v1/server` | anyone | Server ID and which ways in are on |
| POST | `/v1/devices` | anyone | Register: `signing_key`, `agreement_key`, `agreement_sig`, and `token` or `password` if needed |
| POST | `/v1/sessions/challenge` | anyone | `device_id` → `challenge` |
| POST | `/v1/sessions` | anyone | `device_id`, `challenge`, `signature` over `deaddrop/session/v1\n<server_id>\n<challenge>` → session `token` (one hour) |
| GET | `/v1/devices/me` | device | Who am I, and what am I here: `device_id`, `operator`, `admin`, `may_create` |
| DELETE | `/v1/devices/me` | device | Delete this device, its memberships and the channels it owns. `leaves`: a signed leave for each channel it is in, kept for those channels' owners. `closed`: a signed closed record for each channel it owns, kept for those channels' members. Both lists must be there, and either may be empty |

A device ID is base32 of the first ten bytes of SHA-256 of the signing key. `agreement_sig`
is the signing key's signature over `deaddrop/agreement-key/v1\n<base64 agreement key>`.

### Operators and server admins

An operator used an operator token: when it registered, or since. A server admin is a
device an operator has appointed. "Staff" below means either.

| Method | Path | Who | Purpose |
|---|---|---|---|
| POST | `/v1/operator/claim` | device, even one waiting for approval | `{"token": "..."}`: an operator token makes the caller an operator (and lets it in, if it was waiting) and is spent. Anything else is refused. Answers with `operator`, `admin`, `may_create` |
| GET, PUT | `/v1/operator/settings` | operator | `open`, `tokens`, `approval`, and `anyone_creates` (left as it is when a PUT does not mention it) |
| PUT | `/v1/operator/password` | operator | `{"password": "..."}` sets it, `null` removes it |
| PUT | `/v1/operator/devices/{device}/admin` | operator | `{"admin": true}` makes the device a server admin, `false` takes that away |
| POST | `/v1/operator/invites` | staff | `uses`, `ttl` (seconds) → `token` |
| GET | `/v1/operator/devices` | staff | Every device, its status, and whether it is an `operator` or an `admin` |
| POST | `/v1/operator/devices/{device}/approve` | staff | Approve a pending device |
| DELETE | `/v1/operator/devices/{device}` | staff | Remove a device from the server. A server admin cannot remove an operator or another server admin |

A new server accepts invite tokens only, and lets only its staff create channels.

**Wrong server passwords** are limited to ten in ten minutes per network address (per /64
network for IPv6). After that the address is refused the password way in until ten
minutes after its last wrong guess. This is the only use the server makes of an address:
the count is held in memory only, each wrong guess is logged (see Logs), and a caller who
gets the password right is never recorded. If a proxy is put in front of the server, every
caller appears to come from the proxy, and the limit becomes one shared limit.

### Channels

| Method | Path | Who | Purpose |
|---|---|---|---|
| GET | `/v1/channels` | device | My channels, my open join requests, proof for each channel I am no longer in (`removed`), and what I am on this server (`me`: `operator`, `admin`, `may_create`) |
| POST | `/v1/channels` | staff, or anyone if `anyone_creates` | Create: signed `channel` record and a signed `roster` naming only the owner |
| GET | `/v1/channels/{channel}` | device | Signed record, owner's key, roster version |
| PUT | `/v1/channels/{channel}` | owner | New signed record (higher version): name, maximum message age, `admins`. Optional `roster`: a new signed roster put in force in the same step |
| DELETE | `/v1/channels/{channel}` | owner | Delete the channel and its queue. `closed`: the owner's signed closed record, without which nothing is deleted |
| POST | `/v1/channels/{channel}/invites` | owner, admin | `uses`, `ttl` → `token` |
| POST | `/v1/channels/{channel}/join-requests` | device | Ask to join: `token`, `name`, `stamp` |
| GET | `/v1/channels/{channel}/join-requests` | owner, admin | Who is asking with an invite the caller made, with their stamps and keys |
| DELETE | `/v1/channels/{channel}/join-requests/{device}` | owner, admin | Decline (an admin: a request made with their own invite) |
| PUT | `/v1/channels/{channel}/roster` | owner, admin | New signed roster (higher version), signed by the caller and saying so (`by`) |
| GET | `/v1/channels/{channel}/members` | member | Signed channel record and the owner's key, signed roster and the key it was signed with (`roster_key`), who has left since (`left`), what the leavers signed (`leaves`), every member's keys |
| DELETE | `/v1/channels/{channel}/members/me` | member | Leave. `leave`: the member's signed leave, without which nobody has left |
| DELETE | `/v1/channels/{channel}/removal` | device | I have seen the proof that I am out of this channel; stop keeping it |

A `stamp` is made by the asker's phone with a secret from the invite that this server
never sees (HMAC-SHA256 over `deaddrop/join/v1\n<channel>\n<device>\n<name>`, base64).
The server keeps it and hands it to the owner, whose phone lets in only a request whose
stamp it can check. The server cannot check one, make one, or move one to another device
or name.

**Admins.** The channel record lists the device IDs of the channel's admins, and only
the owner signs it. A roster is accepted from the owner or an admin, must be signed by
whoever sends it, and must list the owner and every admin: so to take an admin out, or
to stop someone being an admin whose roster is the one in force, the owner sends the new
record and a new roster in one `PUT /v1/channels/{channel}`. Each invite is its maker's:
a request to join is shown only to whoever made the invite it came with, since only
their phone can check its stamp. When someone stops being an admin, their invites and
the requests made with them are deleted.

A new roster may list anyone in the roster it replaces and anyone who has asked to join,
and nobody else. Delivery starts only for those who asked: a member who has left stays
left for as long as the owner goes on listing them.

`left` is the server's own word and nothing more. A **leave** is a record the leaving
device signs (`deaddrop/leave/v1`: channel, device ID, the roster version it held), and
is what a channel owner's phone checks before it signs a roster without that member. The
server checks a leave before keeping it, keeps it with the signing key (the device may
be deleted by the time anyone reads it), and deletes it when the owner's roster no
longer lists the member or lets them back in.

**Proof of removal.** A phone gives up a channel's keys only on a signature, so the
server keeps one for each phone that needs it and lists them as `removed` in
`GET /v1/channels`: `{"id", "owner_key", "roster", "roster_key", "channel"}` with the
roster that dropped the device, the key it was signed with, and the owner's channel
record that says whether that signer is an admin; or `{"id", "owner_key", "closed"}`
with the owner's closed record (`deaddrop/closed/v1`: the channel) when the channel is
deleted. A member who left gets
none; their phone gave the channel up itself. A proof is deleted when the device says it
has seen it, when the device is let back in or deleted, or after 30 days. Deleting a
channel replaces the rosters kept this way for it with the closed record, or simply
deletes them if the owner sent none.

### Messaging keys and prekeys

| Method | Path | Who | Purpose |
|---|---|---|---|
| PUT | `/v1/keys` | device | Publish signed messaging `keys`; add `one_time` prekeys (up to 50 a time, 100 kept) and a `fallback` |
| GET | `/v1/keys` | device | How many of my prekeys are left |
| POST | `/v1/channels/{channel}/keys/claim` | member | `devices` (each once) → each one's signed messaging keys and one prekey |

Messaging keys are a signed record (context `deaddrop/messaging-keys/v1`) signed by the
device's own signing key. A prekey is `{"key", "signature"}`, signed with the Ed25519 key
in that record over `deaddrop/prekey/v1\n<device>\n<key>`. A one-time prekey is handed
out once and deleted; when none are left the fallback is handed out instead. `GET
/v1/channels/{channel}/members` also returns each member's `messaging_keys`.

**One member cannot use up another's one-time prekeys.** A device is handed at most five
of any one device's one-time prekeys in 24 hours. After that a claim gives it that
device's fallback (`"fallback": true` in the answer), or no prekey if the device has
published no fallback, and takes nothing from the stock. The count is per pair of
devices, whatever the channel. It is held in memory only, forgotten 24 hours after each
prekey was handed out, and never logged; a restart clears it. A request that is refused
counts for nothing. Publishing a new `fallback` replaces the old one, which phones do
every week (`docs/PROTOCOL.md` section 6).

The server checks that messaging keys are signed by the device publishing them. Phones
do not rely on that and check the whole chain themselves.

### The queue

| Method | Path | Who | Purpose |
|---|---|---|---|
| POST | `/v1/channels/{channel}/messages` | member | `body` (base64, up to 64 KiB sealed), optional `to` (some members only) |
| GET | `/v1/queue` | device | Everything waiting for me, oldest first |
| POST | `/v1/queue/ack` | device | `ids`: I have safely stored these |
| GET | `/v1/events` | device | WebSocket: live delivery |

A message is deleted when every recipient has acknowledged it, or when it is older than
the channel's maximum message age, whichever comes first. A member who is removed, leaves
or deletes their device no longer counts as a recipient.

**WebSocket.** First frame from the client: `{"token": "<session token>"}`. The server
answers `{"type":"ready"}`, then sends `{"type":"message","id","channel","sender","body","sent","expires"}`
for everything waiting and everything new, and `{"type":"changed"}` when a channel, roster
or join request the device can see has changed. The client acknowledges with
`{"ack": ["<id>", ...]}`.

## Tests

`cargo test -p deaddropd`. `tests/on_disk.rs` runs against a real database file and
searches the files for a message's bytes after it has been delivered or has expired.
