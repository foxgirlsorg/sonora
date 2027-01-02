//! Devices and listening sessions on a Navidrome that lists the `foxgirlsConnect` extension,
//! behind the provider-neutral channel of `music::connect`. The server relays state and
//! commands between the account's devices: `connectEvents` streams them here, and
//! `connectState`, `connectCommand` and `connectSession` send ours.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use music::connect::{
    Command, Connect, Device, DeviceKind, Elsewhere, Event, Invite, Jam, JamMember, Mode, Naming,
    QueueEdit, QueueLimits, QueuedTrack, Repeat, Request, Rights, Roster, Shuffle, Snapshot, Start,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::client::SubsonicClient;
use music::escape::component as escape_component;

/// The OpenSubsonic extension that says the server relays devices and sessions.
const EXTENSION: &str = "foxgirlsConnect";
/// The server pings every 15 seconds, so a stream silent this long is dead.
const SILENCE: Duration = Duration::from_secs(40);
/// How long a device has to take playback it was handed.
const MOVE_LIMIT: Duration = Duration::from_secs(20);
/// How far a session guest may drift from the host before seeking.
const DRIFT: Duration = Duration::from_secs(3);
/// The length and alphabet of a session code.
const CODE_LENGTH: usize = 8;
/// The target that stands for the host of the session the account takes part in.
const SESSION: &str = "session";
/// The queue the account's apps exchange: 50 songs before the current one and 500 in all.
const QUEUE_LIMITS: QueueLimits = QueueLimits {
    recent: 50,
    upcoming: 449,
    shown: 449,
};
/// How many songs one `add` carries, as many as a reported queue.
const ADD_LIMIT: usize = 500;

/// What a device plays, as the server carries it. Times are in seconds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct State {
    song_id: String,
    title: String,
    artist: String,
    cover_art: String,
    duration: f64,
    position: f64,
    volume: f64,
    playing: bool,
    queue: Vec<String>,
    index: usize,
    /// Missing when the device cannot be told to change it, as `repeat` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    shuffle: Option<bool>,
    /// Kept as text, so a mode this app does not know leaves the rest readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat: Option<String>,
    /// Whether the device takes the `jump` command.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    jump: bool,
    /// Whether the device takes the `add`, `remove` and `move` commands.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    edit: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Player {
    id: String,
    name: String,
    kind: String,
    state: Option<State>,
    /// How old `state` was when sent, in milliseconds.
    age: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Listening {
    code: String,
    host: String,
    is_host: bool,
    guest_control: bool,
    /// Missing on a server that does not let guests change the queue.
    guest_queue: Option<bool>,
    members: Vec<String>,
    state: Option<State>,
    age: u64,
    /// The account's device that takes part, when it is not this one.
    device_id: String,
}

impl Listening {
    /// What a guest may do to the host's playback.
    fn rights(&self) -> Rights {
        let edits = self.state.as_ref().is_some_and(|state| state.edit);
        Rights {
            playback: self.guest_control,
            start: false,
            queue: self.guest_queue == Some(true) && edits,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Invited {
    code: String,
    host: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Devices {
    devices: Vec<Player>,
    /// The session this app is in.
    session: Option<Listening>,
    /// A session that only another of the account's devices is in.
    account_session: Option<Listening>,
    invites: Option<Vec<Invited>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Order {
    action: String,
    position: f64,
    volume: f64,
    index: usize,
    queue: Vec<String>,
    playing: bool,
    /// The song `jump`, `remove` and `move` expect at `index`.
    #[serde(skip_serializing_if = "String::is_empty")]
    song_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    shuffle: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat: Option<String>,
    /// Where a `move` ends, counted without the moved song.
    to: usize,
    /// Whether an `add` goes after the current song instead of at the end.
    next: bool,
    /// The session member who sent the command, which the server fills in.
    #[serde(skip_serializing_if = "String::is_empty")]
    by: String,
}

/// What the event stream task hands the worker.
enum Heard {
    Devices(Devices),
    Order(Order),
    Lost,
}

/// A handoff waiting for its target to play, after which the source stops.
struct Move {
    source: String,
    target: String,
    song: String,
    playing: bool,
    until: Instant,
}

/// Gives `client` the device channel when its server has one, and leaves it alone otherwise, so
/// a stock Navidrome shows no device controls.
pub(crate) async fn attach(mut client: SubsonicClient, slug: &str) -> SubsonicClient {
    if !client.lists(EXTENSION).await {
        return client;
    }
    let me = device_id(slug);
    let (handle, requests, events) = Connect::new(me.clone());
    let worker = Worker::new(client.clone(), me, events);
    tokio::spawn(worker.run(requests));
    let handle = handle
        .with_queue_jump()
        .with_jumps_anywhere()
        .with_plain_shuffle()
        .with_queue_limits(QUEUE_LIMITS);
    client.connect = Some(Arc::new(handle));
    client
}

/// This installation's id on the server's device list, made once and kept.
fn device_id(slug: &str) -> String {
    let path = music::credentials::dir(slug).join("device");
    if let Ok(id) = std::fs::read_to_string(&path)
        && !id.trim().is_empty()
    {
        return id.trim().to_owned();
    }
    let id = format!("sonora-{:016x}", fastrand::u64(..));
    if let Err(error) = music::credentials::write(&path, id.as_bytes()) {
        log::warn!("subsonic: cannot keep the device id: {error:#}");
    }
    id
}

struct Worker {
    client: SubsonicClient,
    me: String,
    events: UnboundedSender<Event>,
    heard: UnboundedSender<Heard>,
    incoming: Option<UnboundedReceiver<Heard>>,
    stream: Option<JoinHandle<()>>,
    name: String,
    known: Devices,
    received: Instant,
    online: bool,
    published: Option<Arc<Snapshot>>,
    /// The title, artist and cover of the last published song, which the other devices show.
    label: (String, String, String, String),
    /// The other device the player shows and steers.
    chosen: Option<String>,
    moving: Option<Move>,
    others_playing: HashSet<String>,
    invited: HashSet<String>,
    jam: Option<Jam>,
    /// The song and play state a session guest last took from the host.
    followed: Option<(String, bool)>,
}

impl Worker {
    fn new(client: SubsonicClient, me: String, events: UnboundedSender<Event>) -> Self {
        let (heard, incoming) = unbounded_channel();
        Self {
            client,
            me,
            events,
            heard,
            incoming: Some(incoming),
            stream: None,
            name: device_name(&Naming::default()),
            known: Devices::default(),
            received: Instant::now(),
            online: false,
            published: None,
            label: Default::default(),
            chosen: None,
            moving: None,
            others_playing: HashSet::new(),
            invited: HashSet::new(),
            jam: None,
            followed: None,
        }
    }

    async fn run(mut self, mut requests: UnboundedReceiver<Request>) {
        let Some(mut incoming) = self.incoming.take() else {
            return;
        };
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => self.asked(request).await,
                    None => break,
                },
                Some(heard) = incoming.recv() => self.hear(heard).await,
                _ = tick.tick() => self.expire(),
            }
        }
        self.disconnect();
    }

    fn emit(&self, event: Event) {
        self.events.send(event).ok();
    }

    fn connect(&mut self) {
        self.disconnect();
        self.stream = Some(tokio::spawn(listen(
            self.client.clone(),
            self.me.clone(),
            self.name.clone(),
            self.heard.clone(),
        )));
    }

    fn disconnect(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
        self.online = false;
    }

    async fn asked(&mut self, request: Request) {
        match request {
            Request::Mode(Mode::Off) => {
                self.disconnect();
                self.known = Devices::default();
                self.chosen = None;
                self.moving = None;
                self.roster();
            }
            Request::Mode(_) => self.connect(),
            Request::Rename(naming) => {
                self.name = device_name(&naming);
                if self.stream.is_some() {
                    self.connect();
                }
            }
            Request::Publish(snapshot) => self.publish(snapshot).await,
            Request::Transfer(target) => self.transfer(target).await,
            Request::Control(target, command) => self.control(&target, command).await,
            Request::Jump { device, track, .. } => self.jump(&device, track).await,
            Request::Start => self.session(&[("action", "create")], Event::JamFailed).await,
            Request::Join(code) => {
                self.session(&[("action", "join"), ("code", &code)], Event::JamFailed)
                    .await
            }
            Request::Leave => {
                self.session(&[("action", "leave")], Event::LeaveFailed)
                    .await
            }
            Request::Peek(link) => {
                let invite = session_code(&link).map(|code| Invite {
                    link: code,
                    jam: Jam::default(),
                });
                self.emit(Event::Invite(invite));
            }
            Request::TakeSeat => {
                let Some(code) = self.known.account_session.as_ref().map(|s| s.code.clone()) else {
                    return;
                };
                self.take_seat(&code).await;
            }
            Request::GuestControl(on) => self.allow_guests("guestControl", on).await,
            Request::GuestQueue(on) => self.allow_guests("guestQueue", on).await,
            Request::Kick(_) => log::debug!("connect: the server cannot remove a member"),
        }
    }

    /// Joins the session `code` in place of the account's device that is in it.
    async fn take_seat(&mut self, code: &str) {
        self.session(
            &[("action", "join"), ("code", code), ("move", "true")],
            Event::JamFailed,
        )
        .await
    }

    async fn allow_guests(&mut self, action: &str, on: bool) {
        let enabled = match on {
            true => "true",
            false => "false",
        };
        self.session(
            &[("action", action), ("enabled", enabled)],
            Event::GuestsFailed,
        )
        .await
    }

    async fn session(&mut self, params: &[(&str, &str)], failed: Event) {
        let mut all = vec![("deviceId", self.me.as_str())];
        all.extend_from_slice(params);
        if let Err(error) = self.client.call("connectSession", &all).await {
            log::warn!("connect: the session request failed: {error:#}");
            self.emit(failed);
        }
    }

    async fn publish(&mut self, snapshot: Option<Arc<Snapshot>>) {
        self.published = snapshot;
        let playing = self.published.as_ref().is_some_and(|now| now.playing);
        if playing {
            self.chosen = None;
        }
        self.send_state().await;

        let arrived = self.moving.as_ref().is_some_and(|moving| {
            moving.target == self.me
                && self.published.as_ref().is_some_and(|now| {
                    now.playing == moving.playing
                        && now.track.as_ref().is_some_and(|t| t.id == moving.song)
                })
        });
        if arrived && let Some(moving) = self.moving.take() {
            self.order(&moving.source, action("pause")).await;
        }
        self.roster();
    }

    async fn send_state(&mut self) {
        if !self.online {
            return;
        }
        let state = match self.published.clone() {
            Some(now) => {
                let mut state = state_of(&now);
                if !state.song_id.is_empty() {
                    self.describe(&state.song_id).await;
                    state.title = self.label.1.clone();
                    state.artist = self.label.2.clone();
                    state.cover_art = self.label.3.clone();
                }
                state
            }
            None => State::default(),
        };
        let Ok(json) = serde_json::to_string(&state) else {
            return;
        };
        let params = [("deviceId", self.me.as_str()), ("state", json.as_str())];
        if let Err(error) = self.client.call("connectState", &params).await {
            log::debug!("connect: cannot report playback: {error:#}");
        }
    }

    /// Reads what the other devices show for the song `id`, once per song.
    async fn describe(&mut self, id: &str) {
        if self.label.0 == id {
            return;
        }
        match self.client.call("getSong", &[("id", id)]).await {
            Ok(answer) => {
                let text = |key: &str| answer["song"][key].as_str().unwrap_or_default().to_owned();
                self.label = (id.to_owned(), text("title"), text("artist"), text("coverArt"));
            }
            Err(error) => log::debug!("connect: cannot read the playing song: {error:#}"),
        }
    }

    async fn order(&self, target: &str, order: Order) -> bool {
        let Ok(json) = serde_json::to_string(&order) else {
            return false;
        };
        let params = [
            ("deviceId", self.me.as_str()),
            ("target", target),
            ("command", json.as_str()),
        ];
        match self.client.call("connectCommand", &params).await {
            Ok(_) => true,
            Err(error) => {
                log::warn!("connect: the device did not take a command: {error:#}");
                false
            }
        }
    }

    /// The session whose host is the one to control when `target` is: the one this app is in, or
    /// the one that the device `target` follows.
    fn followed_by(&self, target: &str) -> Option<&Listening> {
        match (&self.known.session, &self.known.account_session) {
            (Some(session), _) => Some(session).filter(|s| !s.is_host && target == SESSION),
            (None, Some(other)) => Some(other).filter(|s| !s.is_host && target == s.device_id),
            (None, None) => None,
        }
    }

    /// The state of the device `id`, or of the host it follows, moved on to where it is by now.
    fn state_on(&self, id: &str) -> Option<State> {
        if let Some(session) = self.followed_by(id) {
            let mut state = session.state.clone()?;
            state.position = position_now(&state, session.age, self.received);
            return Some(state);
        }
        let player = self.known.devices.iter().find(|player| player.id == id)?;
        let mut state = player.state.clone()?;
        state.position = position_now(&state, player.age, self.received);
        Some(state)
    }

    async fn transfer(&mut self, target: String) {
        let playing_here = self.published.as_ref().is_some_and(|now| now.playing);
        let remote = match playing_here {
            true => None,
            false => self.elsewhere_id(),
        };
        let source = remote.clone().unwrap_or_else(|| self.me.clone());
        if source == target {
            return;
        }
        // the music is the host's, so only which device listens along can change
        if let Some(code) = self.followed_by(&source).map(|s| s.code.clone()) {
            match target == self.me {
                true => self.take_seat(&code).await,
                false => self.emit(Event::TransferFailed(target)),
            }
            return;
        }
        let state = match &remote {
            Some(id) => self.state_on(id),
            None => self.published.as_ref().map(|now| state_of(now)),
        };
        let Some(state) = state.filter(|state| !state.song_id.is_empty()) else {
            // nothing to carry over, so the device picked is where what comes next plays
            self.chosen = Some(target).filter(|id| *id != self.me);
            self.roster();
            return;
        };
        self.moving = Some(Move {
            source,
            target: target.clone(),
            song: state.song_id.clone(),
            playing: state.playing,
            until: Instant::now() + MOVE_LIMIT,
        });
        if target == self.me {
            self.chosen = None;
            self.start_here(&state);
            return;
        }
        if !self.order(&target, transfer_of(state)).await {
            self.moving = None;
            self.emit(Event::TransferFailed(target));
        }
    }

    /// Has this app play what `state` describes.
    fn start_here(&self, state: &State) {
        self.emit(Event::Command(Command::Start(Start {
            state: Arc::new(snapshot_of(state)),
            preserve_queue: true,
            restart: true,
        })));
    }

    /// Asks `target` to play another row of its queue. A device that takes no `jump` is handed
    /// the queue again from that row.
    async fn jump(&mut self, target: &str, track: QueuedTrack) {
        let takes = self.state_on(target).is_some_and(|state| state.jump);
        let Some(index) = place_of(&track.uid).filter(|_| takes) else {
            return self.control(target, Command::SelectQueue(track.uid)).await;
        };
        let order = Order {
            index,
            song_id: track.id,
            ..action("jump")
        };
        let target = match self.followed_by(target) {
            Some(_) => SESSION,
            None => target,
        };
        self.order(target, order).await;
    }

    async fn control(&mut self, target: &str, command: Command) {
        let volume = matches!(command, Command::Volume(_));
        let order = match command {
            Command::Play => action("play"),
            Command::Pause => action("pause"),
            Command::Next => action("next"),
            Command::Previous => action("prev"),
            Command::Seek(at) => Order {
                position: at.as_secs_f64(),
                ..action("seek")
            },
            Command::Volume(level) => Order {
                volume: f64::from(level),
                ..action("volume")
            },
            Command::Start(start) => {
                let mut state = state_of(&start.state);
                state.playing = start.state.playing;
                if state.song_id.is_empty() {
                    return;
                }
                transfer_of(state)
            }
            Command::SetQueue { upcoming } => {
                let Some(mut state) = self.state_on(target) else {
                    return;
                };
                state.queue = queue_of(&state);
                state.queue.truncate(state.index + 1);
                state.queue.extend(upcoming.into_iter().map(|t| t.id));
                transfer_of(state)
            }
            Command::Enqueue { id, .. } => {
                let Some(mut state) = self.state_on(target) else {
                    return;
                };
                state.queue = queue_of(&state);
                state.queue.push(id);
                transfer_of(state)
            }
            Command::SelectQueue(uid) => {
                let Some(mut state) = self.state_on(target) else {
                    return;
                };
                state.queue = queue_of(&state);
                let Some(index) = place_of(&uid).filter(|at| *at < state.queue.len()) else {
                    return;
                };
                state.index = index;
                state.position = 0.;
                state.playing = true;
                transfer_of(state)
            }
            Command::Shuffle(mode) => Order {
                shuffle: Some(mode.shuffles()),
                ..action("shuffle")
            },
            Command::Repeat(mode) => Order {
                repeat: Some(repeat_name(mode).to_owned()),
                ..action("repeat")
            },
            Command::Edit(edit) => {
                let Some(order) = self
                    .state_on(target)
                    .and_then(|state| edit_order(&state, edit))
                else {
                    return;
                };
                order
            }
            Command::Released => return,
        };
        // everything but its own volume is up to the host a device follows, who takes no transfer
        let target = match self.followed_by(target) {
            Some(_) if order.action == "transfer" => return,
            Some(_) if !volume => SESSION,
            _ => target,
        };
        self.order(target, order).await;
    }

    async fn hear(&mut self, heard: Heard) {
        match heard {
            Heard::Devices(devices) => {
                let first = !self.online;
                self.online = true;
                self.known = devices;
                self.received = Instant::now();
                if first {
                    self.send_state().await;
                }
                self.finish_move().await;
                self.release();
                self.gathering();
                self.follow();
                self.roster();
            }
            Heard::Order(order) => self.obey(order),
            Heard::Lost => {
                self.online = false;
                self.known = Devices::default();
                self.roster();
            }
        }
    }

    fn obey(&mut self, order: Order) {
        let command = match order.action.as_str() {
            "play" => Command::Play,
            "pause" => Command::Pause,
            "next" => Command::Next,
            "prev" => Command::Previous,
            "seek" => Command::Seek(seconds(order.position)),
            "volume" => Command::Volume(order.volume.clamp(0., 1.) as f32),
            "transfer" => {
                let Some(song) = order.queue.get(order.index) else {
                    return;
                };
                self.chosen = None;
                return self.start_here(&State {
                    song_id: song.clone(),
                    position: order.position,
                    playing: order.playing,
                    index: order.index,
                    queue: order.queue,
                    shuffle: order.shuffle,
                    repeat: order.repeat,
                    ..State::default()
                });
            }
            "shuffle" => match order.shuffle {
                Some(on) => Command::Shuffle(on.into()),
                None => return,
            },
            "repeat" => match order.repeat.as_deref().and_then(repeat_of) {
                Some(mode) => Command::Repeat(mode),
                None => return,
            },
            "jump" => {
                let now = self.published.as_deref();
                match now.and_then(|now| jump_command(now, order.index, &order.song_id)) {
                    Some(command) => command,
                    None => return,
                }
            }
            "add" | "remove" | "move" => {
                match edit_command(self.published.as_deref(), order) {
                    Some(edit) => Command::Edit(edit),
                    None => return,
                }
            }
            _ => return,
        };
        self.emit(Event::Command(command));
    }

    async fn finish_move(&mut self) {
        let Some(moving) = &self.moving else {
            return;
        };
        let target = moving.target.clone();
        let taken = target != self.me
            && self
                .state_on(&target)
                .is_some_and(|s| s.song_id == moving.song && s.playing == moving.playing);
        if !taken {
            return;
        }
        let Some(moving) = self.moving.take() else {
            return;
        };
        self.chosen = Some(moving.target);
        if moving.source == self.me {
            self.published = None;
            self.emit(Event::Command(Command::Released));
        } else {
            self.order(&moving.source, action("pause")).await;
        }
    }

    fn expire(&mut self) {
        let late = self
            .moving
            .as_ref()
            .is_some_and(|moving| Instant::now() > moving.until);
        if late && let Some(moving) = self.moving.take() {
            self.emit(Event::TransferFailed(moving.target));
        }
    }

    /// Lets go of playback this app holds paused once another device starts playing, so the
    /// player shows that device.
    fn release(&mut self) {
        let playing: HashSet<String> = self
            .known
            .devices
            .iter()
            .filter(|p| p.id != self.me)
            .filter(|p| p.state.as_ref().is_some_and(|s| s.playing))
            .map(|p| p.id.clone())
            .collect();
        let started = playing.iter().any(|id| !self.others_playing.contains(id));
        self.others_playing = playing;
        let paused = self.published.as_ref().is_some_and(|now| !now.playing);
        if started && paused && !self.guest() && self.moving.is_none() {
            self.published = None;
            self.chosen = None;
            self.emit(Event::Command(Command::Released));
        }
    }

    fn guest(&self) -> bool {
        self.known.session.as_ref().is_some_and(|s| !s.is_host)
    }

    fn gathering(&mut self) {
        let joined = self.known.session.as_ref();
        let session = joined.or(self.known.account_session.as_ref());
        let jam = session.map(|session| Jam {
            members: session
                .members
                .iter()
                .map(|name| member(name, &session.host, self.client.username()))
                .collect(),
            owner: session.is_host,
            link: Some(session.code.clone()),
            guest_control: Some(session.guest_control),
            guest_queue: session.guest_queue,
            device: match joined {
                Some(_) => None,
                None => self
                    .known
                    .devices
                    .iter()
                    .find(|player| player.id == session.device_id)
                    .map(|player| player.name.clone()),
            },
        });
        if jam != self.jam {
            self.jam = jam.clone();
            self.emit(Event::Jam(jam));
        }
        for invite in self.known.invites.clone().unwrap_or_default() {
            if !self.invited.insert(invite.code.clone()) {
                continue;
            }
            let host = member(&invite.host, &invite.host, self.client.username());
            self.emit(Event::Invite(Some(Invite {
                link: invite.code,
                jam: Jam {
                    members: vec![host],
                    ..Jam::default()
                },
            })));
        }
    }

    /// Keeps a session guest on the host's song, play state and position.
    fn follow(&mut self) {
        let Some(session) = self.known.session.as_ref().filter(|s| !s.is_host) else {
            self.followed = None;
            return;
        };
        let Some(state) = session.state.as_ref().filter(|s| !s.song_id.is_empty()) else {
            return;
        };
        let at = position_now(state, session.age, self.received);
        let next = (state.song_id.clone(), state.playing);
        match &self.followed {
            Some((song, playing)) if *song == next.0 => {
                if *playing != next.1 {
                    let command = match next.1 {
                        true => Command::Play,
                        false => Command::Pause,
                    };
                    self.emit(Event::Command(command));
                }
                let here = self.published.as_ref().map(|now| now.live_position());
                if here.is_some_and(|here| here.abs_diff(seconds(at)) > DRIFT) {
                    self.emit(Event::Command(Command::Seek(seconds(at))));
                }
            }
            _ => self.start_here(&State {
                position: at,
                queue: vec![state.song_id.clone()],
                index: 0,
                // a guest plays along and keeps its own modes
                shuffle: None,
                repeat: None,
                ..state.clone()
            }),
        }
        self.followed = Some(next);
    }

    /// The other device the player shows: the chosen one, else whichever plays.
    fn elsewhere_id(&self) -> Option<String> {
        let others = || self.known.devices.iter().filter(|p| p.id != self.me);
        let chosen = self
            .chosen
            .as_ref()
            .and_then(|id| others().find(|p| p.id == *id));
        chosen
            .or_else(|| {
                others().find(|p| {
                    p.state
                        .as_ref()
                        .is_some_and(|s| s.playing && !s.song_id.is_empty())
                })
            })
            .map(|p| p.id.clone())
    }

    fn roster(&mut self) {
        let devices: Vec<Device> = self
            .known
            .devices
            .iter()
            .filter(|player| player.id != self.me)
            .map(device)
            .collect();
        if let Some(elsewhere) = self.hosted_elsewhere() {
            return self.emit(Event::Roster(Roster {
                devices,
                elsewhere: Some(elsewhere),
            }));
        }
        let hidden = self.guest() || self.published.as_ref().is_some_and(|now| now.playing);
        let shown = match hidden {
            true => None,
            false => self.elsewhere_id(),
        };
        // a device that was shown stays shown after it pauses
        if shown.is_some() {
            self.chosen = shown.clone();
        }
        let elsewhere = shown.and_then(|id| {
            let device = devices.iter().find(|device| device.id == id)?.clone();
            let state = self.state_on(&id).unwrap_or_default();
            let rights = match self.followed_by(&id) {
                Some(session) => session.rights(),
                None => Rights {
                    playback: true,
                    start: true,
                    queue: state.edit,
                },
            };
            Some(Elsewhere {
                device,
                ours: false,
                rights,
                state: Arc::new(snapshot_of(&state)),
            })
        });
        self.emit(Event::Roster(Roster { devices, elsewhere }));
    }

    /// The host's playback while this app listens along, whose queue is the one to show.
    fn hosted_elsewhere(&self) -> Option<Elsewhere> {
        let session = self.followed_by(SESSION)?;
        let state = self.state_on(SESSION).filter(|s| !s.song_id.is_empty())?;
        Some(Elsewhere {
            device: Device {
                id: SESSION.to_owned(),
                name: session.host.clone(),
                kind: DeviceKind::Other,
                volume: 1.,
            },
            ours: true,
            rights: session.rights(),
            state: Arc::new(snapshot_of(&state)),
        })
    }
}

/// Holds the event stream open, asking again with a growing pause when it drops.
async fn listen(client: SubsonicClient, me: String, name: String, heard: UnboundedSender<Heard>) {
    let mut wait = Duration::from_secs(2);
    loop {
        match stream(&client, &me, &name, &heard).await {
            Ok(()) => wait = Duration::from_secs(2),
            Err(error) => {
                log::debug!("connect: the event stream ended: {error:#}");
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        }
        if heard.send(Heard::Lost).is_err() {
            break;
        }
        tokio::time::sleep(wait).await;
    }
}

async fn stream(
    client: &SubsonicClient,
    me: &str,
    name: &str,
    heard: &UnboundedSender<Heard>,
) -> Result<()> {
    let url = format!(
        "{}&deviceId={}&name={}&kind=desktop",
        client.endpoint("connectEvents"),
        escape_component(me),
        escape_component(name),
    );
    let mut response = client
        .http
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let events = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    anyhow::ensure!(events, "the server answered without an event stream");

    let mut buffer = Vec::new();
    let mut event = String::new();
    loop {
        let chunk = tokio::time::timeout(SILENCE, response.chunk())
            .await
            .context("the event stream went silent")?
            .map_err(reqwest::Error::without_url)?;
        let Some(chunk) = chunk else {
            return Ok(());
        };
        buffer.extend_from_slice(&chunk);
        while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            if let Some(kind) = line.strip_prefix("event: ") {
                event = kind.to_owned();
                continue;
            }
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let message = match event.as_str() {
                "devices" => serde_json::from_str(data).map(Heard::Devices),
                "command" => serde_json::from_str(data).map(Heard::Order),
                _ => continue,
            };
            match message {
                Ok(message) => {
                    if heard.send(message).is_err() {
                        return Ok(());
                    }
                }
                Err(error) => log::warn!("connect: cannot read a {event} event: {error}"),
            }
        }
    }
}

fn device_name(naming: &Naming) -> String {
    let computer = gethostname::gethostname().to_string_lossy().into_owned();
    let both = format!("Sonora on {computer}");
    match naming {
        Naming::App => "Sonora".to_owned(),
        Naming::Computer => computer,
        Naming::Custom(name) if !name.trim().is_empty() => name.trim().to_owned(),
        Naming::AppOnComputer | Naming::Custom(_) => both,
    }
}

fn device(player: &Player) -> Device {
    Device {
        id: player.id.clone(),
        name: player.name.clone(),
        kind: match player.kind.as_str() {
            "phone" => DeviceKind::Phone,
            "tablet" => DeviceKind::Tablet,
            _ => DeviceKind::Computer,
        },
        volume: player
            .state
            .as_ref()
            .map_or(1., |state| state.volume.clamp(0., 1.) as f32),
    }
}

fn member(name: &str, host: &str, me: &str) -> JamMember {
    JamMember {
        id: name.to_owned(),
        username: name.to_owned(),
        name: name.to_owned(),
        image: None,
        host: name == host,
        you: name.eq_ignore_ascii_case(me),
        provider: None,
    }
}

/// The session code `text` holds, if it is one.
fn session_code(text: &str) -> Option<String> {
    let code = text.trim().to_ascii_uppercase();
    (code.len() == CODE_LENGTH && code.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(code)
}

fn action(name: &str) -> Order {
    Order {
        action: name.to_owned(),
        ..Order::default()
    }
}

fn transfer_of(state: State) -> Order {
    Order {
        action: "transfer".to_owned(),
        position: state.position,
        index: state.index,
        playing: state.playing,
        queue: queue_of(&state),
        shuffle: state.shuffle,
        repeat: state.repeat,
        ..Order::default()
    }
}

/// The queue of `state`, which is the song alone for a device that sends none.
fn queue_of(state: &State) -> Vec<String> {
    match state.queue.is_empty() {
        true => vec![state.song_id.clone()],
        false => state.queue.clone(),
    }
}

/// The place in the reported queue that a row's uid from `snapshot_of` names.
fn place_of(uid: &str) -> Option<usize> {
    uid.strip_prefix('q')?.parse().ok()
}

/// What a jump to `index` of the reported queue asks of this app, which reported `now`. The queue
/// may have changed since, so the row nearest to `index` holding the song `id` is taken, and the
/// jump is ignored when none does. The song that plays is played on rather than selected, since
/// selecting it would pause it.
fn jump_command(now: &Snapshot, index: usize, id: &str) -> Option<Command> {
    let (at, row) = row_near(now, index, id)?;
    Some(match now.track.is_some() && at == now.previous.len() {
        true => Command::Play,
        false => Command::SelectQueue(row.uid.clone()),
    })
}

/// The row of `now` nearest to `index` that holds the song `id`, with its place.
fn row_near<'a>(now: &'a Snapshot, index: usize, id: &str) -> Option<(usize, &'a QueuedTrack)> {
    now.previous
        .iter()
        .chain(&now.track)
        .chain(&now.upcoming)
        .enumerate()
        .filter(|(_, row)| row.id == id)
        .min_by_key(|(at, _)| at.abs_diff(index))
}

/// What an `add`, `remove` or `move` asks of this app, which reported `now`. The song that plays
/// stays where it is.
fn edit_command(now: Option<&Snapshot>, order: Order) -> Option<QueueEdit> {
    if order.action == "add" {
        return (!order.queue.is_empty()).then(|| QueueEdit::Add {
            ids: order.queue,
            next: order.next,
            added_by: Some(order.by).filter(|by| !by.is_empty()),
        });
    }
    let now = now?;
    let (at, row) = row_near(now, order.index, &order.song_id)?;
    if now.track.is_some() && at == now.previous.len() {
        return None;
    }
    let row = row.clone();
    Some(match order.action.as_str() {
        "remove" => QueueEdit::Remove(row),
        _ => QueueEdit::Move {
            row,
            to: order.to.saturating_sub(now.previous.len() + 1),
        },
    })
}

/// `edit` as it is asked of a device that reported `state`.
fn edit_order(state: &State, edit: QueueEdit) -> Option<Order> {
    Some(match edit {
        QueueEdit::Add { mut ids, next, .. } => {
            ids.truncate(ADD_LIMIT);
            Order {
                queue: ids,
                next,
                ..action("add")
            }
        }
        QueueEdit::Remove(row) => Order {
            index: place_of(&row.uid)?,
            song_id: row.id,
            ..action("remove")
        },
        QueueEdit::Move { row, to } => Order {
            index: place_of(&row.uid)?,
            song_id: row.id,
            to: state.index + 1 + to,
            ..action("move")
        },
    })
}

fn repeat_name(mode: Repeat) -> &'static str {
    match mode {
        Repeat::Off => "off",
        Repeat::All => "all",
        Repeat::One => "one",
    }
}

fn repeat_of(name: &str) -> Option<Repeat> {
    match name {
        "off" => Some(Repeat::Off),
        "all" => Some(Repeat::All),
        "one" => Some(Repeat::One),
        _ => None,
    }
}

fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value.max(0.)).unwrap_or_default()
}

fn position_now(state: &State, age: u64, received: Instant) -> f64 {
    let moved = match state.playing {
        true => (Duration::from_millis(age) + received.elapsed()).as_secs_f64(),
        false => 0.,
    };
    let at = state.position + moved;
    match state.duration > 0. {
        true => at.min(state.duration),
        false => at,
    }
}

fn state_of(snapshot: &Snapshot) -> State {
    let Some(track) = &snapshot.track else {
        return State {
            volume: f64::from(snapshot.volume),
            ..State::default()
        };
    };
    // a start made from a whole collection can name more than the server takes
    let skipped = snapshot.previous.len().saturating_sub(QUEUE_LIMITS.recent);
    let queue = snapshot
        .previous
        .iter()
        .skip(skipped)
        .chain([track])
        .chain(snapshot.upcoming.iter().take(QUEUE_LIMITS.upcoming))
        .map(|row| row.id.clone())
        .collect();
    State {
        song_id: track.id.clone(),
        duration: snapshot.duration.as_secs_f64(),
        position: snapshot.live_position().as_secs_f64(),
        volume: f64::from(snapshot.volume),
        playing: snapshot.playing,
        queue,
        index: snapshot.previous.len() - skipped,
        shuffle: snapshot.shuffle.map(Shuffle::shuffles),
        repeat: snapshot.repeat.map(|mode| repeat_name(mode).to_owned()),
        jump: true,
        edit: true,
        ..State::default()
    }
}

/// `state` as the app reads another device's playback. A row's uid is its place in the queue.
fn snapshot_of(state: &State) -> Snapshot {
    let volume = state.volume.clamp(0., 1.) as f32;
    let shuffle = state.shuffle.map(Shuffle::from);
    let repeat = state.repeat.as_deref().and_then(repeat_of);
    if state.song_id.is_empty() {
        return Snapshot {
            volume,
            shuffle,
            repeat,
            ..Snapshot::default()
        };
    }
    let queue = queue_of(state);
    let index = state.index.min(queue.len().saturating_sub(1));
    let row = |(at, id): (usize, &String)| {
        let mut row = QueuedTrack::new(id.clone(), false);
        row.uid = format!("q{at}");
        row
    };
    let from = index.saturating_sub(QUEUE_LIMITS.recent);
    let mut current = row((index, &state.song_id));
    current.id = state.song_id.clone();
    Snapshot {
        track: Some(current),
        previous: queue
            .iter()
            .enumerate()
            .take(index)
            .skip(from)
            .map(row)
            .collect(),
        upcoming: queue
            .iter()
            .enumerate()
            .skip(index + 1)
            .take(QUEUE_LIMITS.upcoming)
            .map(row)
            .collect(),
        playing: state.playing,
        position: seconds(state.position),
        duration: seconds(state.duration),
        volume,
        shuffle,
        repeat,
        stamp: Some(SystemTime::now()),
        ..Snapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use music::connect::{Command, QueueEdit, Repeat, Shuffle};

    use super::{
        Devices, Order, State, action, edit_command, edit_order, jump_command, session_code,
        snapshot_of, state_of,
    };

    fn queue(songs: usize, index: usize) -> State {
        let queue: Vec<String> = (0..songs).map(|at| at.to_string()).collect();
        State {
            song_id: queue[index].clone(),
            queue,
            index,
            ..State::default()
        }
    }

    #[test]
    fn a_long_queue_survives_the_round_trip() {
        let state = queue(120, 40);
        let back = state_of(&snapshot_of(&state));
        assert_eq!(back.queue, state.queue);
        assert_eq!(back.index, 40);
    }

    #[test]
    fn a_queue_is_cut_to_500_songs_around_the_current_one() {
        let back = state_of(&snapshot_of(&queue(700, 100)));
        assert_eq!(back.queue.len(), 500);
        assert_eq!(back.queue[0], "50");
        assert_eq!(back.index, 50);
    }

    #[test]
    fn shuffle_and_repeat_tell_off_from_missing() {
        let read = |json: &str| snapshot_of(&serde_json::from_str::<State>(json).unwrap());
        let set = read(r#"{"songId":"a","shuffle":true,"repeat":"one"}"#);
        assert_eq!(set.shuffle, Some(Shuffle::On));
        assert_eq!(set.repeat, Some(Repeat::One));
        let off = read(r#"{"songId":"a","shuffle":false,"repeat":"off"}"#);
        assert_eq!(off.shuffle, Some(Shuffle::Off));
        assert_eq!(off.repeat, Some(Repeat::Off));
        let missing = read(r#"{"songId":"a","repeat":"sideways"}"#);
        assert_eq!(missing.shuffle, None);
        assert_eq!(missing.repeat, None);

        let sent = serde_json::to_string(&state_of(&off)).unwrap();
        assert!(sent.contains(r#""shuffle":false"#));
        let sent = serde_json::to_string(&state_of(&missing)).unwrap();
        assert!(!sent.contains("shuffle") && !sent.contains("repeat"));
    }

    #[test]
    fn a_jump_finds_its_row_in_a_queue_that_moved() {
        let mut state = queue(5, 2);
        state.queue[4] = "0".to_owned();
        let now = snapshot_of(&state);
        let select = |uid: &str| Some(Command::SelectQueue(uid.to_owned()));
        assert_eq!(jump_command(&now, 4, "0"), select("q4"));
        assert_eq!(jump_command(&now, 1, "0"), select("q0"));
        assert_eq!(jump_command(&now, 0, "3"), select("q3"));
        assert_eq!(jump_command(&now, 2, "2"), Some(Command::Play));
        assert_eq!(jump_command(&now, 2, "9"), None);
    }

    #[test]
    fn a_move_lands_where_the_other_device_meant() {
        let state = queue(6, 2);
        let now = snapshot_of(&state);
        // the last song, to the place right after the current one
        let asked = QueueEdit::Move {
            row: now.upcoming[2].clone(),
            to: 0,
        };
        let order = edit_order(&state, asked.clone()).unwrap();
        assert_eq!((order.index, order.to), (5, 3));
        assert_eq!(edit_command(Some(&now), order), Some(asked));
    }

    #[test]
    fn the_playing_song_is_not_removed() {
        let now = snapshot_of(&queue(3, 1));
        let remove = |index: usize| Order {
            index,
            song_id: index.to_string(),
            ..action("remove")
        };
        assert_eq!(edit_command(Some(&now), remove(1)), None);
        let last = now.upcoming[0].clone();
        assert_eq!(
            edit_command(Some(&now), remove(2)),
            Some(QueueEdit::Remove(last))
        );
    }

    #[test]
    fn a_guest_has_only_the_rights_the_host_gives() {
        let rights = |session: &str| {
            let json = format!(r#"{{"devices":[],"accountSession":{session}}}"#);
            let known: Devices = serde_json::from_str(&json).unwrap();
            known.account_session.unwrap().rights()
        };
        let open = rights(r#"{"guestControl":true,"guestQueue":true,"state":{"edit":true}}"#);
        assert!(open.playback && open.queue && !open.start);
        // an older server says nothing of the queue, and an older host takes no changes
        assert!(!rights(r#"{"guestControl":true,"state":{"edit":true}}"#).queue);
        assert!(!rights(r#"{"guestQueue":true,"state":{}}"#).queue);
    }

    #[test]
    fn a_queue_survives_the_round_trip() {
        let state = State {
            song_id: "b".to_owned(),
            queue: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            index: 1,
            position: 12.,
            ..State::default()
        };
        let back = state_of(&snapshot_of(&state));
        assert_eq!(back.queue, state.queue);
        assert_eq!(back.index, 1);
        assert_eq!(back.position, 12.);
    }

    #[test]
    fn only_a_code_names_a_session() {
        assert_eq!(session_code(" abcd2345 "), Some("ABCD2345".to_owned()));
        assert_eq!(session_code("https://x"), None);
    }
}
