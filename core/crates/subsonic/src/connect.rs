//! Devices and listening sessions on a Navidrome that lists the `foxgirlsConnect` extension,
//! behind the provider-neutral channel of `music::connect`. The server relays state and
//! commands between the account's devices: `connectEvents` streams them here, and
//! `connectState`, `connectQueue`, `connectCommand` and `connectSession` send ours.
//!
//! A server of version 2 names one main device, whose whole queue it keeps for the others. Older
//! servers and devices exchange a window of song ids instead.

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

use self::shared::{Active, Edit, Entry, Shared, Source, Upload};

use crate::client::SubsonicClient;
use music::escape::component as escape_component;

mod shared;

/// The OpenSubsonic extension that says the server relays devices and sessions.
const EXTENSION: &str = "foxgirlsConnect";
/// The OpenSubsonic extension that smart shuffle needs, which compares songs by their sound.
const ALIKE: &str = "sonicSimilarity";
/// The newest version of the protocol this app speaks.
const PROTOCOL: u32 = 2;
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
/// The app reports its whole queue, of which the longest one the server keeps is taken. Another
/// device's is shown some way ahead, since its songs are read one by one.
const QUEUE_LIMITS: QueueLimits = QueueLimits {
    recent: shared::LIMIT,
    upcoming: shared::LIMIT,
    shown: 449,
};
/// The window of the queue version 1 exchanges: this many songs, some of them before the current.
const WINDOW: usize = 500;
const WINDOW_PAST: usize = 50;
/// How long the main device may be gone before this app goes on with its queue.
const GONE: Duration = Duration::from_secs(3);
/// How long to wait after the shared queue could not be read.
const READ_AGAIN: Duration = Duration::from_secs(3);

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
    /// Whether smart shuffle is on, missing when the device does not offer it.
    #[serde(skip_serializing_if = "Option::is_none")]
    smart: Option<bool>,
    /// Whether similar songs follow the queue, missing when the device cannot be told to change it.
    #[serde(skip_serializing_if = "Option::is_none")]
    endless: Option<bool>,
    /// Whether the music waits for the song to load, which is no pause.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    held: bool,
    /// The current place in the shared queue, which `index` then counts in and `queue` leaves out.
    #[serde(skip_serializing_if = "String::is_empty")]
    entry: String,
    /// How long ago the listener started the music, in milliseconds.
    playing_for: u64,
}

impl State {
    /// Whether it plays, or is about to go on.
    fn on(&self) -> bool {
        self.playing || self.held
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Player {
    id: String,
    name: String,
    kind: String,
    /// The newest version of the protocol it speaks, missing on a server of version 1.
    protocol: u32,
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
    /// The main device, while there is one.
    active: Option<Active>,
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
    /// Missing from a device that knows no smart shuffle.
    #[serde(skip_serializing_if = "Option::is_none")]
    smart: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endless: Option<bool>,
    /// The whole queue of a `transfer`, in place of `queue`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entries: Vec<Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
    /// The exact place in the shared queue that `index` stands for.
    #[serde(skip_serializing_if = "String::is_empty")]
    entry: String,
    /// The number of the main device it is meant for. The server refuses it once another is.
    #[serde(skip_serializing_if = "is_zero")]
    number: i64,
}

fn is_zero(number: &i64) -> bool {
    *number == 0
}

/// What the event stream task hands the worker.
enum Heard {
    Devices(Devices),
    Queue(Edit),
    Order(Order),
    Lost,
}

/// The queue as the server has it from this app, while it is the main device.
struct Sent {
    number: i64,
    version: i64,
    source: Option<Source>,
    entries: Vec<Entry>,
}

/// What the main device last played, which this app goes on with once that device is gone.
struct Kept {
    device: String,
    queue: Arc<Shared>,
    state: State,
    /// Since when there is no main device.
    gone: Option<Instant>,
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
    let smart = client.lists(ALIKE).await;
    let (handle, requests, events) = Connect::new(me.clone());
    let worker = Worker::new(client.clone(), me, smart, events);
    tokio::spawn(worker.run(requests));
    let handle = handle
        .with_queue_jump()
        .with_jumps_anywhere()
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
    /// Whether this app offers smart shuffle on this server.
    smart: bool,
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
    /// The main device's queue, while that is another device.
    shared: Option<Arc<Shared>>,
    /// When reading the shared queue may be tried again after it failed.
    read_again: Instant,
    sent: Option<Sent>,
    /// The number of this app as the main device whose queue the server did not take.
    refused: Option<i64>,
    /// The place of the current song in the queue last reported.
    reported: usize,
    /// When the listener started the music that plays here.
    since: Option<Instant>,
    /// Until when this app may become the main device by a queue it was handed paused.
    claiming: Option<Instant>,
    kept: Option<Kept>,
}

impl Worker {
    fn new(
        client: SubsonicClient,
        me: String,
        smart: bool,
        events: UnboundedSender<Event>,
    ) -> Self {
        let (heard, incoming) = unbounded_channel();
        Self {
            client,
            me,
            smart,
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
            shared: None,
            read_again: Instant::now(),
            sent: None,
            refused: None,
            reported: 0,
            since: None,
            claiming: None,
            kept: None,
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
                _ = tick.tick() => {
                    self.expire();
                    self.inherit();
                    if self.read_shared().await {
                        self.roster();
                    }
                }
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
                self.shared = None;
                self.kept = None;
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
            Request::Start => {
                self.session(&[("action", "create")], Event::JamFailed)
                    .await
            }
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
            self.kept = None;
        }
        self.since = self.since.filter(|_| playing);
        if playing {
            self.since.get_or_insert_with(Instant::now);
        }
        self.send_state().await;

        let arrived = self.moving.as_ref().is_some_and(|moving| {
            moving.target == self.me
                && self.published.as_ref().is_some_and(|now| {
                    now.playing == moving.playing
                        && now.track.as_ref().is_some_and(|t| t.id == moving.song)
                })
        });
        // a server that names a main device stops the others itself
        if arrived
            && let Some(moving) = self.moving.take()
            && !self.shares()
        {
            self.order(&moving.source, action("pause")).await;
        }
        self.roster();
    }

    /// Whether the server names a main device and keeps its queue.
    fn shares(&self) -> bool {
        self.protocol(&self.me) >= PROTOCOL
    }

    /// The version of the protocol the device `id` speaks.
    fn protocol(&self, id: &str) -> u32 {
        let player = self.known.devices.iter().find(|player| player.id == id);
        player.map_or(0, |player| player.protocol)
    }

    /// The main device, when that is another one.
    fn main(&self) -> Option<&Active> {
        self.known
            .active
            .as_ref()
            .filter(|a| a.device_id != self.me)
    }

    /// The number this app has as the main device.
    fn mine(&self) -> Option<i64> {
        let active = self.known.active.as_ref()?;
        (active.device_id == self.me).then_some(active.number)
    }

    /// Brings the queue the server keeps of this app up to date, with an edit where that is enough.
    /// Says where in it the current song is, or nothing while this app is not the main device.
    async fn share(&mut self, now: &Snapshot) -> Option<(String, usize)> {
        let number = self.mine()?;
        let (entries, at) = shared::entries_of(now)?;
        let source = shared::source_of(now.context.as_ref());
        let key = entries[at].key.clone();
        let before = self
            .sent
            .take()
            .filter(|sent| sent.number == number && sent.source == source);
        // the clock keeps the versions growing across restarts
        let clock = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or_default());
        let version = clock.max(before.as_ref().map_or(0, |sent| sent.version + 1));
        let edit = before.and_then(|sent| {
            let splices = shared::splices(&sent.entries, &entries)?;
            Some((sent.version, splices))
        });

        let taken = match edit {
            Some((base, splices)) if splices.is_empty() => Some(base),
            Some((base, splices)) => {
                let edit = Edit {
                    number,
                    base,
                    version,
                    splices,
                };
                let edit = serde_json::to_string(&edit).ok()?;
                self.send_queue("edit", &edit).await.then_some(version)
            }
            None => None,
        };
        let taken = match taken {
            Some(version) => version,
            // the server may have another queue than this app thinks
            None => {
                let upload = Upload {
                    version,
                    source: source.as_ref(),
                    entries: &entries,
                };
                let upload = serde_json::to_string(&upload).ok()?;
                if !self.send_queue("queue", &upload).await {
                    self.refused = Some(number);
                    return None;
                }
                version
            }
        };
        self.refused = None;
        self.sent = Some(Sent {
            number,
            version: taken,
            source,
            entries,
        });
        Some((key, at))
    }

    async fn send_queue(&self, kind: &str, json: &str) -> bool {
        let params = [("deviceId", self.me.as_str()), (kind, json)];
        match self.client.call("connectQueue", &params).await {
            Ok(_) => true,
            Err(error) => {
                log::debug!("connect: the server did not take the queue: {error:#}");
                false
            }
        }
    }

    /// Reads the main device's queue when this app lacks it or has an older one, saying whether it
    /// did.
    async fn read_shared(&mut self) -> bool {
        let Some(active) = self.main().cloned() else {
            return false;
        };
        let held = self
            .shared
            .as_ref()
            .map(|queue| (queue.number, queue.version));
        if active.queue_version == 0
            || held == Some((active.number, active.queue_version))
            || Instant::now() < self.read_again
        {
            return false;
        }
        let read = self.client.call("connectQueue", &[]).await;
        match read.and_then(|mut answer| Shared::read(&mut answer)) {
            // another device took over meanwhile, which the next event tells
            Ok(queue) if queue.number != active.number => false,
            Ok(queue) => {
                self.shared = Some(Arc::new(queue));
                true
            }
            Err(error) => {
                log::debug!("connect: cannot read the shared queue: {error:#}");
                self.read_again = Instant::now() + READ_AGAIN;
                false
            }
        }
    }

    async fn send_state(&mut self) {
        if !self.online {
            return;
        }
        let state = match self.published.clone() {
            Some(now) => {
                let mut state = state_of(&now);
                if self.shares() {
                    state.smart = self.smart.then_some(now.shuffle == Some(Shuffle::Smart));
                    state.held = now.playing && now.waiting;
                    state.playing = now.playing && !now.waiting;
                    state.playing_for = self
                        .since
                        .map_or(0, |since| since.elapsed().as_millis() as u64);
                    if let Some((entry, index)) = self.share(&now).await {
                        state.entry = entry;
                        state.index = index;
                        state.queue.clear();
                    }
                }
                self.reported = state.index;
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
                self.label = (
                    id.to_owned(),
                    text("title"),
                    text("artist"),
                    text("coverArt"),
                );
            }
            Err(error) => log::debug!("connect: cannot read the playing song: {error:#}"),
        }
    }

    async fn order(&self, target: &str, mut order: Order) -> bool {
        if let Some(main) = self.main().filter(|main| main.device_id == target) {
            order.number = main.number;
        }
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

    /// The queue of the device `id`, when that is the main one and its queue is known.
    fn shared_by(&self, id: &str) -> Option<&Arc<Shared>> {
        let main = self.main().filter(|main| main.device_id == id)?;
        let guest = self.followed_by(id).is_some();
        self.shared
            .as_ref()
            .filter(|queue| !guest && queue.number == main.number)
    }

    /// What the device `id` plays, with its whole queue where the server keeps that.
    fn snapshot_on(&self, id: &str) -> Option<Snapshot> {
        let state = self.state_on(id)?;
        Some(match self.shared_by(id) {
            Some(queue) if state.queue.is_empty() => snapshot_in(queue, &state),
            _ => snapshot_of(&state),
        })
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
        let now = match &remote {
            Some(id) => self.snapshot_on(id).map(Arc::new),
            None => self.published.clone(),
        };
        let carried = now.and_then(|now| Some((now.track.as_ref()?.id.clone(), now)));
        let Some((song, now)) = carried else {
            // nothing to carry over, so the device picked is where what comes next plays
            self.chosen = Some(target).filter(|id| *id != self.me);
            self.roster();
            return;
        };
        self.moving = Some(Move {
            source,
            target: target.clone(),
            song,
            playing: now.playing,
            until: Instant::now() + MOVE_LIMIT,
        });
        // a paused queue makes its device the main one only when it comes by way of the server
        if target == self.me && (now.playing || !self.shares()) {
            self.chosen = None;
            self.start_here(now);
            return;
        }
        let Some(order) = self.handover(&target, &now) else {
            return;
        };
        if !self.order(&target, order).await {
            self.moving = None;
            self.emit(Event::TransferFailed(target));
        }
    }

    /// Has this app play `state`.
    fn start_here(&self, state: Arc<Snapshot>) {
        self.emit(Event::Command(Command::Start(Start {
            state,
            preserve_queue: true,
            restart: true,
        })));
    }

    /// The command that has `target` play `now`, with as much of the queue as it understands.
    fn handover(&self, target: &str, now: &Snapshot) -> Option<Order> {
        if self.protocol(target) < PROTOCOL {
            let state = state_of(now);
            return (!state.song_id.is_empty()).then(|| transfer_of(state));
        }
        let (entries, index) = shared::entries_of(now)?;
        Some(Order {
            position: now.live_position().as_secs_f64(),
            index,
            playing: now.playing,
            shuffle: now.shuffle.map(Shuffle::shuffles),
            smart: now.shuffle.map(|mode| mode == Shuffle::Smart),
            repeat: now.repeat.map(|mode| repeat_name(mode).to_owned()),
            entry: entries[index].key.clone(),
            source: shared::source_of(now.context.as_ref()),
            entries,
            ..action("transfer")
        })
    }

    /// Where the row `uid` of the device `target` is in its queue, with its key in the shared one.
    fn place_on(&self, target: &str, uid: &str) -> Option<(usize, String)> {
        match self.shared_by(target).and_then(|queue| queue.position(uid)) {
            Some(at) => Some((at, uid.to_owned())),
            None => Some((place_of(uid)?, String::new())),
        }
    }

    /// Asks `target` to play another row of its queue. A device that takes no `jump` is handed
    /// the queue again from that row.
    async fn jump(&mut self, target: &str, track: QueuedTrack) {
        let takes = self.state_on(target).is_some_and(|state| state.jump);
        let Some((index, entry)) = self.place_on(target, &track.uid).filter(|_| takes) else {
            return self.control(target, Command::SelectQueue(track.uid)).await;
        };
        let order = Order {
            index,
            entry,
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
                let Some(order) = self.handover(target, &start.state) else {
                    return;
                };
                order
            }
            command @ (Command::SetQueue { .. }
            | Command::Enqueue { .. }
            | Command::SelectQueue(_)) => {
                let changed = self
                    .snapshot_on(target)
                    .and_then(|now| requeued(now, command));
                let Some(order) = changed.and_then(|now| self.handover(target, &now)) else {
                    return;
                };
                order
            }
            Command::Shuffle(mode) => Order {
                shuffle: Some(mode.shuffles()),
                // a device that offers no smart shuffle is only told on or off
                smart: self
                    .state_on(target)
                    .and_then(|state| state.smart)
                    .map(|_| mode == Shuffle::Smart),
                ..action("shuffle")
            },
            Command::Repeat(mode) => Order {
                repeat: Some(repeat_name(mode).to_owned()),
                ..action("repeat")
            },
            Command::Autoplay(on) => Order {
                endless: Some(on),
                ..action("endless")
            },
            Command::Edit(edit) => {
                let Some(mut order) = self.state_on(target).and_then(|state| {
                    let at = match self.shared_by(target) {
                        Some(queue) => queue.place(&state.entry, &state.song_id, state.index)?,
                        None => state.index,
                    };
                    edit_order(at, edit, |uid| self.place_on(target, uid))
                }) else {
                    return;
                };
                order
                    .queue
                    .truncate(match self.protocol(target) >= PROTOCOL {
                        true => shared::LIMIT,
                        false => WINDOW,
                    });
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
                let main = self.known.active.as_ref().map(|active| active.number);
                self.online = true;
                self.known = devices;
                self.received = Instant::now();
                // every device goes along to a new main one, whatever it showed before
                if self.known.active.as_ref().map(|active| active.number) != main {
                    self.chosen = None;
                }
                let owed = self.mine().is_some_and(|number| {
                    self.refused != Some(number)
                        && self.sent.as_ref().is_none_or(|sent| sent.number != number)
                });
                if first || owed && self.published.is_some() {
                    self.send_state().await;
                }
                self.read_shared().await;
                self.keep();
                self.finish_move().await;
                self.release();
                self.gathering();
                self.follow();
                self.roster();
            }
            // the devices follow every edit, and are what is shown anew
            Heard::Queue(edit) => {
                let made_on = |queue: &Arc<Shared>| {
                    queue.number == edit.number && queue.version < edit.version
                };
                if self.shared.as_ref().is_some_and(made_on)
                    && let Some(mut queue) = self.shared.take()
                    && Arc::make_mut(&mut queue).apply(edit)
                {
                    self.shared = Some(queue);
                }
            }
            Heard::Order(order) => self.obey(order),
            Heard::Lost => {
                self.online = false;
                self.shared = None;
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
                let Some(mut now) = handed(order) else {
                    return;
                };
                if now.shuffle == Some(Shuffle::Smart) && !self.smart {
                    now.shuffle = Some(Shuffle::On);
                }
                self.chosen = None;
                self.claiming = Some(Instant::now() + MOVE_LIMIT);
                return self.start_here(Arc::new(now));
            }
            "shuffle" => {
                let own = self.published.as_ref().and_then(|now| now.shuffle);
                match shuffle_asked(&order, own) {
                    Some(Shuffle::Smart) if !self.smart => Command::Shuffle(Shuffle::On),
                    Some(mode) => Command::Shuffle(mode),
                    None => return,
                }
            }
            "repeat" => match order.repeat.as_deref().and_then(repeat_of) {
                Some(mode) => Command::Repeat(mode),
                None => return,
            },
            "endless" => match order.endless {
                Some(on) => Command::Autoplay(on),
                None => return,
            },
            "jump" => {
                let now = self.published.as_deref();
                match now.and_then(|now| jump_command(now, self.reported, &order)) {
                    Some(command) => command,
                    None => return,
                }
            }
            "add" | "remove" | "move" => {
                match edit_command(self.published.as_deref(), self.reported, order) {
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
                .is_some_and(|s| s.song_id == moving.song && s.on() == moving.playing);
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
        } else if !self.shares() {
            self.order(&moving.source, action("pause")).await;
        }
    }

    /// Remembers what the main device plays, for when it is gone.
    fn keep(&mut self) {
        if self.mine().is_some() {
            self.kept = None;
            return;
        }
        let Some(id) = self.main().map(|main| main.device_id.clone()) else {
            let listed = &self.known.devices;
            // one that is still there has ended its queue itself
            self.kept = self
                .kept
                .take()
                .filter(|kept| listed.iter().all(|player| player.id != kept.device));
            if let Some(kept) = &mut self.kept {
                kept.gone.get_or_insert_with(Instant::now);
            }
            return;
        };
        if let (Some(queue), Some(mut state)) = (self.shared_by(&id).cloned(), self.state_on(&id)) {
            state.playing = false;
            state.held = false;
            self.kept = Some(Kept {
                device: id,
                queue,
                state,
                gone: None,
            });
        }
    }

    /// Goes on with the queue of the main device once that is gone, paused where it was, so the
    /// listener can press play on any device that showed it.
    fn inherit(&mut self) {
        let gone = self.kept.as_ref().and_then(|kept| kept.gone);
        if !self.online || self.guest() || gone.is_none_or(|gone| gone.elapsed() < GONE) {
            return;
        }
        if let Some(kept) = self.kept.take()
            && self.published.is_none()
        {
            self.start_here(Arc::new(snapshot_in(&kept.queue, &kept.state)));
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
        if self.shares() {
            return self.release_to_main();
        }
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

    /// Lets go of playback this app holds paused while another device is the main one. Two that
    /// play go on until one of them stops, which then shows the other.
    fn release_to_main(&mut self) {
        if self.main().is_none() {
            self.claiming = None;
            return;
        }
        let claiming = self.claiming.is_some_and(|until| Instant::now() < until);
        let paused = self.published.as_ref().is_some_and(|now| !now.playing);
        if paused && !claiming && !self.guest() && self.moving.is_none() {
            self.published = None;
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
            _ => self.start_here(Arc::new(snapshot_of(&State {
                position: at,
                queue: vec![state.song_id.clone()],
                index: 0,
                // a guest plays along and keeps its own modes
                shuffle: None,
                repeat: None,
                endless: None,
                ..state.clone()
            }))),
        }
        self.followed = Some(next);
    }

    /// The other device the player shows: the chosen one, else the main one, else whichever plays.
    fn elsewhere_id(&self) -> Option<String> {
        let others = || self.known.devices.iter().filter(|p| p.id != self.me);
        let chosen = self
            .chosen
            .as_ref()
            .and_then(|id| others().find(|p| p.id == *id));
        let main = self
            .main()
            .and_then(|main| others().find(|p| p.id == main.device_id));
        chosen
            .or(main)
            .or_else(|| {
                others().find(|p| {
                    p.state
                        .as_ref()
                        .is_some_and(|s| s.on() && !s.song_id.is_empty())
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
        // a device that was shown stays shown after it pauses, which a main one does by itself
        if shown.is_some() && !self.shares() {
            self.chosen = shown.clone();
        }
        let elsewhere = shown.and_then(|id| {
            let device = devices.iter().find(|device| device.id == id)?.clone();
            let rights = match self.followed_by(&id) {
                Some(session) => session.rights(),
                None => Rights {
                    playback: true,
                    start: true,
                    queue: self.state_on(&id).is_some_and(|state| state.edit),
                },
            };
            Some(Elsewhere {
                device,
                ours: false,
                rights,
                state: Arc::new(self.snapshot_on(&id).unwrap_or_default()),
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
        "{}&deviceId={}&name={}&kind=desktop&protocol={PROTOCOL}",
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
                "queue" => serde_json::from_str(data).map(Heard::Queue),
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

/// The playback a `transfer` describes, or `None` when it names no song.
fn handed(order: Order) -> Option<Snapshot> {
    let state = State {
        position: order.position,
        playing: order.playing,
        index: order.index,
        shuffle: order.shuffle,
        smart: order.smart,
        repeat: order.repeat,
        entry: order.entry,
        ..State::default()
    };
    if order.entries.is_empty() {
        return Some(snapshot_of(&State {
            song_id: order.queue.get(order.index)?.clone(),
            queue: order.queue,
            ..state
        }));
    }
    let queue = Shared {
        source: order.source,
        entries: order.entries,
        ..Shared::default()
    };
    let at = queue.position(&state.entry).unwrap_or(state.index);
    let song_id = queue.entries.get(at)?.id.clone();
    Some(snapshot_in(&queue, &State { song_id, ..state }))
}

/// `now` after a change of its queue that a device taking none is handed anew.
fn requeued(mut now: Snapshot, command: Command) -> Option<Snapshot> {
    let track = now.track.take()?;
    match command {
        Command::SetQueue { upcoming } => now.upcoming = upcoming,
        Command::Enqueue { id, .. } => now.upcoming.push(QueuedTrack::new(id, false)),
        Command::SelectQueue(uid) => {
            let mut rows = std::mem::take(&mut now.previous);
            rows.push(track);
            rows.append(&mut now.upcoming);
            let at = rows.iter().position(|row| row.uid == uid)?;
            now.upcoming = rows.split_off(at + 1);
            now.track = rows.pop();
            now.previous = rows;
            now.position = Duration::ZERO;
            now.playing = true;
            now.stamp = None;
            return Some(now);
        }
        _ => return None,
    }
    now.track = Some(track);
    Some(now)
}

/// How a `shuffle` command has this app shuffle, which shuffles as `own`. A device that knows no
/// smart shuffle only says on or off, and on keeps a smart one.
fn shuffle_asked(order: &Order, own: Option<Shuffle>) -> Option<Shuffle> {
    Some(match (order.shuffle?, order.smart) {
        (true, Some(true)) => Shuffle::Smart,
        (true, None) if own == Some(Shuffle::Smart) => Shuffle::Smart,
        (on, _) => on.into(),
    })
}

/// What a `jump` asks of this app, which reported `now` with the current song at `reported`. The
/// song that plays is played on rather than selected, since selecting it would pause it.
fn jump_command(now: &Snapshot, reported: usize, order: &Order) -> Option<Command> {
    let (at, row) = row_of(now, reported, order)?;
    Some(match now.track.is_some() && at == now.previous.len() {
        true => Command::Play,
        false => Command::SelectQueue(row.uid.clone()),
    })
}

/// The row of `now` that `order` means, with its place. A device that shows the whole queue names
/// it. Another one counts in the window it was shown, where the current song was at `reported`.
/// The queue may have changed since, so the nearest row with the song is taken, if there is one.
fn row_of<'a>(
    now: &'a Snapshot,
    reported: usize,
    order: &Order,
) -> Option<(usize, &'a QueuedTrack)> {
    let rows = now
        .previous
        .iter()
        .chain(&now.track)
        .chain(&now.upcoming)
        .enumerate();
    if !order.entry.is_empty() {
        // a song that shuffle lined up again is meant where it is still to come
        return rows.filter(|(_, row)| row.uid == order.entry).last();
    }
    let index = (order.index + now.previous.len()).saturating_sub(reported);
    rows.filter(|(_, row)| row.id == order.song_id)
        .min_by_key(|(at, _)| at.abs_diff(index))
}

/// What an `add`, `remove` or `move` asks of this app, which reported `now` with the current song
/// at `reported`. The song that plays stays where it is.
fn edit_command(now: Option<&Snapshot>, reported: usize, order: Order) -> Option<QueueEdit> {
    if order.action == "add" {
        return (!order.queue.is_empty()).then(|| QueueEdit::Add {
            ids: order.queue,
            next: order.next,
            added_by: Some(order.by).filter(|by| !by.is_empty()),
        });
    }
    let now = now?;
    let (at, row) = row_of(now, reported, &order)?;
    if now.track.is_some() && at == now.previous.len() {
        return None;
    }
    let row = row.clone();
    Some(match order.action.as_str() {
        "remove" => QueueEdit::Remove(row),
        _ => QueueEdit::Move {
            row,
            to: order.to.saturating_sub(reported + 1),
        },
    })
}

/// `edit` as it is asked of a device whose current song is at `at` of its queue. `place` finds a
/// row there by its uid.
fn edit_order(
    at: usize,
    edit: QueueEdit,
    place: impl Fn(&str) -> Option<(usize, String)>,
) -> Option<Order> {
    let on_row = |name: &str, row: QueuedTrack| {
        let (index, entry) = place(&row.uid)?;
        Some(Order {
            index,
            entry,
            song_id: row.id,
            ..action(name)
        })
    };
    match edit {
        QueueEdit::Add { ids, next, .. } => Some(Order {
            queue: ids,
            next,
            ..action("add")
        }),
        QueueEdit::Remove(row) => on_row("remove", row),
        QueueEdit::Move { row, to } => Some(Order {
            to: at + 1 + to,
            ..on_row("move", row)?
        }),
    }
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

/// `snapshot` as a report of version 1, with a window of its queue.
fn state_of(snapshot: &Snapshot) -> State {
    let Some(track) = &snapshot.track else {
        return State {
            volume: f64::from(snapshot.volume),
            ..State::default()
        };
    };
    let at = snapshot.previous.len();
    let skipped = shared::window_start(at + 1 + snapshot.upcoming.len(), at, WINDOW, WINDOW_PAST);
    let queue = snapshot
        .previous
        .iter()
        .chain([track])
        .chain(&snapshot.upcoming)
        .skip(skipped)
        .take(WINDOW)
        .map(|row| row.id.clone())
        .collect();
    State {
        song_id: track.id.clone(),
        duration: snapshot.duration.as_secs_f64(),
        position: snapshot.live_position().as_secs_f64(),
        volume: f64::from(snapshot.volume),
        playing: snapshot.playing,
        queue,
        index: at - skipped,
        shuffle: snapshot.shuffle.map(Shuffle::shuffles),
        repeat: snapshot.repeat.map(|mode| repeat_name(mode).to_owned()),
        endless: snapshot.autoplay,
        jump: true,
        edit: true,
        ..State::default()
    }
}

/// `state` as the app reads another device's playback. A row's uid is its place in the queue.
fn snapshot_of(state: &State) -> Snapshot {
    if state.song_id.is_empty() {
        return Snapshot {
            track: None,
            ..playback_of(state)
        };
    }
    let queue = queue_of(state);
    let index = state.index.min(queue.len().saturating_sub(1));
    let mut rows: Vec<_> = queue
        .into_iter()
        .enumerate()
        .map(|(at, id)| QueuedTrack {
            uid: format!("q{at}"),
            ..QueuedTrack::new(id, false)
        })
        .collect();
    rows[index].id = state.song_id.clone();
    lined_up(rows, index, state)
}

/// `state` with the whole queue the server keeps for its device. Only the song shows while the
/// queue does not hold it yet.
fn snapshot_in(queue: &Shared, state: &State) -> Snapshot {
    let Some(at) = queue.place(&state.entry, &state.song_id, state.index) else {
        return snapshot_of(state);
    };
    Snapshot {
        context: queue.context(),
        whole: true,
        ..lined_up(shared::rows_of(&queue.entries, at), at, state)
    }
}

/// `state` playing the row at `at` of `rows`, which has to be one of them.
fn lined_up(mut rows: Vec<QueuedTrack>, at: usize, state: &State) -> Snapshot {
    let upcoming = rows.split_off(at + 1);
    Snapshot {
        track: rows.pop(),
        previous: rows,
        upcoming,
        ..playback_of(state)
    }
}

/// How `state` plays, without what.
fn playback_of(state: &State) -> Snapshot {
    let shuffle = state.shuffle.map(Shuffle::from);
    Snapshot {
        playing: state.on(),
        waiting: state.held,
        position: seconds(state.position),
        duration: seconds(state.duration),
        volume: state.volume.clamp(0., 1.) as f32,
        shuffle: match (shuffle, state.smart) {
            (Some(Shuffle::On), Some(true)) => Some(Shuffle::Smart),
            _ => shuffle,
        },
        smart: state.smart.is_some(),
        repeat: state.repeat.as_deref().and_then(repeat_of),
        autoplay: state.endless,
        // a song that waits stays where it is
        stamp: (!state.held).then(SystemTime::now),
        ..Snapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use music::connect::{Collection, Command, QueueEdit, Repeat, Shuffle};

    use super::shared::{Entry, Source};
    use super::{
        Devices, Order, State, action, edit_command, edit_order, handed, jump_command, place_of,
        requeued, session_code, shuffle_asked, snapshot_of, state_of,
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
        // near the end the window still holds as many
        let back = state_of(&snapshot_of(&queue(700, 690)));
        assert_eq!((back.queue.len(), back.index), (500, 490));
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
    fn autoplay_tells_off_from_missing() {
        for (json, autoplay) in [
            (r#"{"songId":"a","endless":false}"#, Some(false)),
            (r#"{"songId":"a"}"#, None),
        ] {
            let now = snapshot_of(&serde_json::from_str::<State>(json).unwrap());
            assert_eq!(now.autoplay, autoplay);
            let sent = serde_json::to_string(&state_of(&now)).unwrap();
            assert_eq!(sent.contains(r#""endless":false"#), autoplay.is_some());
        }
    }

    #[test]
    fn a_jump_finds_its_row_in_a_queue_that_moved() {
        let mut state = queue(5, 2);
        state.queue[4] = "0".to_owned();
        let now = snapshot_of(&state);
        let select = |uid: &str| Some(Command::SelectQueue(uid.to_owned()));
        let jump = |reported: usize, index: usize, id: &str| {
            let order = Order {
                index,
                song_id: id.to_owned(),
                ..action("jump")
            };
            jump_command(&now, reported, &order)
        };
        assert_eq!(jump(2, 4, "0"), select("q4"));
        assert_eq!(jump(2, 1, "0"), select("q0"));
        assert_eq!(jump(2, 0, "3"), select("q3"));
        assert_eq!(jump(2, 2, "2"), Some(Command::Play));
        assert_eq!(jump(2, 2, "9"), None);
        // counted in a window that started at the song before the current one
        assert_eq!(jump(1, 3, "0"), select("q4"));
        // the key names the row, whatever the index says
        let order = Order {
            entry: "q4".to_owned(),
            ..action("jump")
        };
        assert_eq!(jump_command(&now, 2, &order), select("q4"));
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
        let place = |uid: &str| Some((place_of(uid)?, String::new()));
        let order = edit_order(state.index, asked.clone(), place).unwrap();
        assert_eq!((order.index, order.to), (5, 3));
        assert_eq!(edit_command(Some(&now), 2, order), Some(asked));
    }

    #[test]
    fn the_playing_song_is_not_removed() {
        let now = snapshot_of(&queue(3, 1));
        let remove = |index: usize| Order {
            index,
            song_id: index.to_string(),
            ..action("remove")
        };
        assert_eq!(edit_command(Some(&now), 1, remove(1)), None);
        let last = now.upcoming[0].clone();
        assert_eq!(
            edit_command(Some(&now), 1, remove(2)),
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
    fn a_whole_queue_is_taken_as_it_was() {
        let entry = |key: &str, order: f64, tag: &str| Entry {
            key: key.to_owned(),
            id: key.to_uppercase(),
            order,
            tag: tag.to_owned(),
        };
        let now = handed(Order {
            entries: vec![
                entry("c", 2., ""),
                entry("a", 0., ""),
                entry("n", 2.5, "next"),
                entry("s", 2.5, "smart"),
                entry("b", 1., ""),
            ],
            entry: "a".to_owned(),
            source: Some(Source {
                kind: "album".to_owned(),
                id: "x".to_owned(),
                ..Source::default()
            }),
            shuffle: Some(true),
            smart: Some(true),
            playing: true,
            ..action("transfer")
        })
        .unwrap();
        assert!(now.whole && now.playing);
        assert_eq!(now.shuffle, Some(Shuffle::Smart));
        assert_eq!(now.context, Some(Collection::Album("x".to_owned())));
        assert_eq!(now.track.unwrap().id, "A");
        assert_eq!(now.previous[0].place, Some(2));
        assert!(now.upcoming[0].queued && now.upcoming[1].recommended);
        assert_eq!(now.upcoming[2].place, Some(1));
    }

    #[test]
    fn a_song_that_loads_is_not_paused() {
        let now = snapshot_of(&State {
            held: true,
            ..queue(3, 1)
        });
        assert!(now.playing && now.waiting);
        assert_eq!(now.live_position(), now.position);
    }

    #[test]
    fn on_keeps_a_smart_shuffle_unless_it_says_so() {
        let asked = |shuffle, smart| {
            let order = Order {
                shuffle: Some(shuffle),
                smart,
                ..action("shuffle")
            };
            shuffle_asked(&order, Some(Shuffle::Smart))
        };
        assert_eq!(asked(true, None), Some(Shuffle::Smart));
        assert_eq!(asked(true, Some(false)), Some(Shuffle::On));
        assert_eq!(asked(false, None), Some(Shuffle::Off));
    }

    #[test]
    fn a_device_that_takes_no_jump_is_handed_its_queue_from_there() {
        let now = snapshot_of(&queue(5, 1));
        let back = requeued(now, Command::SelectQueue("q3".to_owned())).unwrap();
        assert_eq!(back.track.as_ref().unwrap().id, "3");
        assert_eq!((back.previous.len(), back.upcoming.len()), (3, 1));
        assert!(back.playing);
    }

    #[test]
    fn only_a_code_names_a_session() {
        assert_eq!(session_code(" abcd2345 "), Some("ABCD2345".to_owned()));
        assert_eq!(session_code("https://x"), None);
    }
}
