//! A command-line Dead Drop client, for testing servers and for scripts.
//!
//! It is the same engine the phone app uses. The one difference matters: here the
//! device's keys sit in the state file in the clear, where a phone keeps them in secure
//! hardware. Treat the state file like a password.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use deaddrop_client::{Account, ClientError, Event, Link, Wake, WayIn, Why};
use deaddrop_core::encoding::{b64, unb64};
use deaddrop_core::soft::SoftDevice;
use serde_json::{Value, json};

const USAGE: &str = "\
deaddrop: a command-line Decentralized Dead Drop client

USAGE:
    deaddrop --state FILE <command>

    join LINK [--password PASSWORD]      Register on the server a link points to
    status                               This device, its server and its channels
    become-operator LINK                 Run the server this device is on, with an operator link made on its machine
    server-invite                        Make a link that lets a device onto the server (operator, server admin)
    server-password [PASSWORD]           Set the server password, or remove it (operator)
    server-admin DEVICE on|off           Make a device a server admin, or take that away (operator)
    anyone-creates on|off                Whether anyone may create channels, or only those who run the server (operator)
    new-channel NAME --as MY-NAME [--max-age SECONDS]
    invite CHANNEL                       Make a link that lets someone ask to join (owner, admin)
    ask LINK --as MY-NAME                Ask to join the channel a link invites to
    requests CHANNEL                     Who is asking to join with an invite you made (owner, admin)
    admit CHANNEL DEVICE                 Let a device in (owner, admin)
    remove CHANNEL DEVICE                Remove a member (owner, admin)
    admin CHANNEL DEVICE on|off          Make a member an admin of a channel, or take that away (owner)
    leave CHANNEL
    rename CHANNEL NEW-NAME              Rename a channel (owner)
    name CHANNEL MY-NEW-NAME             Change this device's name in a channel
    safety-number DEVICE                 The number to compare with that device's holder
    devices                              Every device on the server (operator, server admin)
    remove-device DEVICE                 Remove a device from the server (operator, server admin)
    leave-server                         Delete this device from the server, with the channels it owns
    send CHANNEL TEXT...
    receive                              Collect and print what is waiting
    listen                               Stay connected and print messages as they arrive

    CHANNEL is a channel's ID or its name. The state file holds this device's keys
    unprotected: keep it private.
";

struct State {
    path: PathBuf,
    keys: SoftDevice,
    account: Account,
}

fn fail(message: impl std::fmt::Display) -> String {
    message.to_string()
}

/// Writes the state file by way of a temporary file, so a crash never leaves half of one.
fn store(path: &Path, keys: &SoftDevice, account: &[u8]) -> Result<(), String> {
    let text = json!({ "keys": b64(&keys.to_bytes()), "account": b64(account) }).to_string();
    let temporary = path.with_extension("writing");
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|_| fail("cannot write the state file"))
}

impl State {
    fn load(path: &Path) -> Result<State, String> {
        let text = std::fs::read_to_string(path).map_err(|_| fail("no state file there yet: use `join` first"))?;
        let saved: Value = serde_json::from_str(&text).map_err(|_| fail("the state file is damaged"))?;
        let part = |name: &str| saved[name].as_str().and_then(unb64).ok_or(fail("the state file is damaged"));
        Ok(State {
            path: path.to_owned(),
            keys: SoftDevice::from_bytes(&part("keys")?).ok_or(fail("the state file is damaged"))?,
            account: Account::from_bytes(&part("account")?).map_err(fail)?,
        })
    }

    fn save(&self) -> Result<(), String> {
        store(&self.path, &self.keys, &self.account.to_bytes())
    }

    /// Finds a channel by ID or by name.
    fn channel(&self, wanted: &str) -> Result<String, String> {
        let matches: Vec<&str> = self
            .account
            .channels()
            .filter(|channel| channel.id == wanted || channel.name == wanted)
            .map(|channel| channel.id.as_str())
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).to_owned()),
            [] => Err(fail(format!("no channel called {wanted} (try `receive` to catch up)"))),
            _ => Err(fail(format!("more than one channel is called {wanted}: use its ID"))),
        }
    }

    fn sync(&mut self) -> Result<Vec<Event>, ClientError> {
        let (path, keys) = (&self.path, &self.keys);
        self.account.sync(keys, &mut |bytes| {
            let _ = store(path, keys, bytes);
        })
    }

    /// Hands the engine a message and has it try the server at once. Returns the
    /// message's ID, by which the engine says what became of it.
    fn send(&mut self, channel: &str, text: &str) -> Result<String, ClientError> {
        let (path, keys) = (&self.path, &self.keys);
        let mut save = |bytes: &[u8]| {
            let _ = store(path, keys, bytes);
        };
        let id = self.account.send(channel, text, &mut save)?;
        self.account.flush(keys, &mut save)?;
        Ok(id)
    }

    /// Says which messages the server has refused for good. Saying so is all this
    /// client does about one, so it then tells the engine they are dealt with.
    fn report_not_sent(&mut self) {
        let refused = self.account.not_sent().to_vec();
        for message in &refused {
            let channel =
                self.account.channel(&message.channel).map_or(message.channel.clone(), |held| held.name.clone());
            let why = match &message.why {
                Why::NotInChannel => "this device is no longer in that channel".to_owned(),
                Why::TooLarge => "it is too large".to_owned(),
                Why::Other(why) => why.clone(),
            };
            println!("A message to {channel} was NOT sent: {why}.");
        }
        if !refused.is_empty() {
            let ids: Vec<String> = refused.into_iter().map(|message| message.id).collect();
            self.account.stored(&ids);
            let _ = self.save();
        }
    }

    /// Prints what a sync returned. Printing is all this client does with a message,
    /// so it then tells the engine they are dealt with.
    fn print(&mut self, events: &[Event]) {
        let mut printed = Vec::new();
        for event in events {
            let name = |id: &str| self.account.channel(id).map_or(id.to_owned(), |channel| channel.name.clone());
            match event {
                Event::Message { id, channel, sender, sender_name, text, .. } => {
                    println!("[{}] {}: {text}", name(channel), sender_name.as_deref().unwrap_or(sender));
                    printed.push(id.clone());
                }
                Event::Unreadable { id, channel, sender } => {
                    println!("[{}] (a message from {sender} could not be read)", name(channel));
                    printed.push(id.clone());
                }
                Event::ChannelsChanged => println!("(your channels have changed: see `status`)"),
            }
        }
        if !printed.is_empty() {
            self.account.stored(&printed);
            let _ = self.save();
        }
        self.report_not_sent();
    }
}

/// Takes `--name VALUE` out of the arguments, if it is there.
fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let Some(at) = args.iter().position(|arg| arg == name) else { return Ok(None) };
    if at + 1 >= args.len() {
        return Err(fail(format!("{name} needs a value")));
    }
    args.remove(at);
    Ok(Some(args.remove(at)))
}

fn on_or_off(word: &str) -> Result<bool, String> {
    match word {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(fail("say on or off")),
    }
}

fn status(account: &Account) {
    println!("Device {} on {}", account.device(), account.address().authority());
    println!("Server fingerprint {}", deaddrop_tls::display(&account.address().fingerprint));
    if account.operator() {
        println!("This device runs the server.");
    } else if account.server_admin() {
        println!("This device is a server admin: it helps run the server.");
    }
    if !account.may_create() && account.approved() {
        println!("Only the people who run this server create channels on it.");
    }
    if !account.approved() {
        println!("Waiting for the operator to approve this device.");
    }
    for channel in account.channels() {
        let role = if channel.owner == account.device() {
            ", owned by this device"
        } else if channel.manages(account.device()) {
            ", this device is an admin"
        } else {
            ""
        };
        println!("\n{} ({}{role})", channel.name, channel.id);
        if channel.unlisted {
            println!("  The server no longer shows this device the channel, with nothing from its owner to say why.");
            println!("  Its keys are kept. `leave` takes it off this device.");
        }
        if let Some(trouble) = &channel.trouble {
            println!("  What the server last showed of this channel did not check out: {trouble}.");
            println!("  It is shown, and used, as it was last verified.");
        }
        println!("  maximum message age: {} seconds", channel.max_age);
        for member in &channel.members {
            let gone = if channel.confirmed.contains(&member.device) {
                " (has left)"
            } else if channel.missing.contains(&member.device) {
                " (no longer on this server; `remove` takes them off the list)"
            } else if channel.left.contains(&member.device) {
                " (the server says they have left; `remove` takes them off the list)"
            } else if channel.distrusted.contains(&member.device) {
                " (their keys do not check out: nothing is sent to them)"
            } else {
                ""
            };
            let role = if member.device == channel.owner {
                " [owner]"
            } else if channel.admins.contains(&member.device) {
                " [admin]"
            } else {
                ""
            };
            println!("  {} {}{role}{gone}", member.device, member.name);
        }
    }
    for channel in account.asked() {
        match account.asked_trouble(channel) {
            Some(trouble) => {
                println!(
                    "\nAsked to join {channel}. This device was let in, but the channel did not check out: {trouble}."
                )
            }
            None => println!("\nAsked to join {channel}; waiting to be let in."),
        }
    }
    if account.unsent() > 0 {
        println!("\n{} message(s) or key hand-over(s) waiting for the server to take them.", account.unsent());
    }
}

fn run() -> Result<(), String> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{USAGE}");
        return Ok(());
    }
    let path = PathBuf::from(option(&mut args, "--state")?.ok_or(fail("--state FILE is needed"))?);
    let my_name = option(&mut args, "--as")?.ok_or(fail("--as MY-NAME is needed"));
    let password = option(&mut args, "--password")?;
    let max_age = option(&mut args, "--max-age")?;
    let mut words = args.into_iter();
    let command = words.next().ok_or(fail("which command?"))?;
    let mut next = |what: &str| words.next().ok_or(fail(format!("that command needs {what}")));

    if command == "join" {
        if path.exists() {
            return Err(fail("that state file already holds a device: use a new file for a new server"));
        }
        let link = Link::parse(&next("a link")?).ok_or(fail(ClientError::BadLink))?;
        let keys = SoftDevice::new();
        let way_in = WayIn { token: link.server_token.clone(), password };
        let account = Account::join(&link.server, &way_in, &keys).map_err(fail)?;
        store(&path, &keys, &account.to_bytes())?;
        println!("Registered as device {} on {}.", account.device(), link.server.authority());
        if account.operator() {
            println!("This device runs the server.");
        }
        if !account.approved() {
            println!("Waiting for the operator to approve this device.");
        }
        return Ok(());
    }

    let mut state = State::load(&path)?;
    // A second handle on the same keys, so the account can be borrowed alongside them.
    let keys = SoftDevice::from_bytes(&state.keys.to_bytes()).expect("just loaded");
    match command.as_str() {
        "status" => status(&state.account),
        "server-invite" => println!("{}", state.account.invite_to_server(&keys, 1, 86_400).map_err(fail)?),
        "server-password" => {
            let password = words.next();
            state.account.set_server_password(&keys, password.as_deref()).map_err(fail)?;
            println!(
                "{}",
                if password.is_some() { "The server password is set." } else { "The server has no password now." }
            );
        }
        "become-operator" => {
            let link = Link::parse(&next("a link")?).ok_or(fail(ClientError::BadLink))?;
            let done = state.account.become_operator(&keys, &link);
            // Stored whatever happened: the token may be spent even if the rest failed.
            state.save()?;
            done.map_err(fail)?;
            println!("This device runs the server.");
            return Ok(());
        }
        "server-admin" => {
            let device = next("a device ID")?;
            let on = on_or_off(&next("on or off")?)?;
            state.account.set_server_admin(&keys, &device, on).map_err(fail)?;
        }
        "anyone-creates" => {
            let on = on_or_off(&next("on or off")?)?;
            state.account.set_anyone_creates(&keys, on).map_err(fail)?;
        }
        "admin" => {
            let channel = state.channel(&next("a channel")?)?;
            let device = next("a device ID")?;
            let on = on_or_off(&next("on or off")?)?;
            state.account.set_admin(&keys, &channel, &device, on).map_err(fail)?;
        }
        "new-channel" => {
            let name = next("a name")?;
            let max_age = match max_age {
                Some(text) => text.parse().map_err(|_| fail("--max-age is a number of seconds"))?,
                None => 86_400,
            };
            let id = state.account.create_channel(&keys, &name, &my_name?, max_age).map_err(fail)?;
            println!("Created {name} ({id}).");
        }
        "invite" => {
            let channel = state.channel(&next("a channel")?)?;
            println!("{}", state.account.invite_to_channel(&keys, &channel, 1, 86_400).map_err(fail)?);
        }
        "ask" => {
            let link = Link::parse(&next("a link")?).ok_or(fail(ClientError::BadLink))?;
            state.account.ask_to_join(&keys, &link, &my_name?).map_err(fail)?;
            println!("Asked. The channel appears once whoever made the invite lets you in.");
        }
        "requests" => {
            let channel = state.channel(&next("a channel")?)?;
            for request in state.account.join_requests(&keys, &channel).map_err(fail)? {
                println!("{} {}", request.device, request.name);
            }
        }
        "admit" => {
            let channel = state.channel(&next("a channel")?)?;
            state.account.admit(&keys, &channel, &next("a device ID")?).map_err(fail)?;
        }
        "remove" => {
            let channel = state.channel(&next("a channel")?)?;
            state.account.remove(&keys, &channel, &next("a device ID")?).map_err(fail)?;
        }
        "leave" => {
            let channel = state.channel(&next("a channel")?)?;
            state.account.leave(&keys, &channel).map_err(fail)?;
        }
        "rename" => {
            let channel = state.channel(&next("a channel")?)?;
            state.account.rename_channel(&keys, &channel, &next("a new name")?).map_err(fail)?;
        }
        "name" => {
            let channel = state.channel(&next("a channel")?)?;
            let name = next("a new name")?;
            let path = state.path.clone();
            let done = state
                .account
                .set_my_name(&keys, &channel, &name, &mut |bytes| {
                    let _ = store(&path, &keys, bytes);
                })
                .map_err(fail)?;
            if !done {
                println!("Asked. The channel's owner's device makes the change when it next collects.");
            }
        }
        "safety-number" => println!("{}", state.account.safety_number(&next("a device ID")?)),
        "devices" => {
            for device in state.account.devices(&keys).map_err(fail)? {
                let notes = [
                    (device.operator, " (runs the server)"),
                    (device.admin, " (server admin)"),
                    (device.waiting, " (waiting for approval)"),
                ];
                let notes: String = notes.iter().filter(|(shown, _)| *shown).map(|(_, note)| *note).collect();
                println!("{}{notes}", device.device);
            }
        }
        "remove-device" => state.account.remove_device(&keys, &next("a device ID")?).map_err(fail)?,
        "leave-server" => {
            state.account.leave_server(&keys).map_err(fail)?;
            println!("This device is deleted from the server. The state file is of no further use.");
        }
        "send" => {
            let channel = state.channel(&next("a channel")?)?;
            let text = words.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                return Err(fail("send needs some text"));
            }
            let id = state.send(&channel, &text).map_err(fail)?;
            if state.account.waiting().contains(&id) {
                println!("The server has not taken the message. It is kept, and goes with the next `receive`.");
            }
            state.report_not_sent();
        }
        "receive" => {
            let events = state.sync().map_err(fail)?;
            state.print(&events);
        }
        "listen" => loop {
            // Collect first, then wait for the server to say there is more. If the
            // connection drops, try again shortly: nothing is lost in between.
            match state.sync() {
                Ok(events) => state.print(&events),
                Err(error) => eprintln!("{error}"),
            }
            match state.account.open_live(&keys) {
                Ok(mut live) => while let Ok(Wake::Quiet) = live.wait(Duration::from_secs(60)) {},
                Err(_) => std::thread::sleep(Duration::from_secs(5)),
            }
        },
        _ => return Err(fail(format!("unknown command {command}"))),
    }
    state.save()
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("error: {problem}");
            ExitCode::FAILURE
        }
    }
}
