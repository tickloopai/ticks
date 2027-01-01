//! The Browser Tick its host launches, one for each session: it connects to the native host of every
//! browser there is, opens its session in the one the user chose or the only one, offers that
//! extension's tools and relays their calls, and shows the session's tabs in its card. While no
//! native host serves, it waits and tries again; once it uses a browser it takes no other by itself.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crossterm::{
    event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    execute,
    style::Print,
};
use futures_util::{Stream, StreamExt};
use ratatui::{Terminal, backend::Backend, layout::Size};
use serde::Serialize;
use serde_json::{Value, json};
use tick_market::{
    config::Settings,
    runtime,
    terminal::{CLICKS_ON, TerminalSession, VisibleTerminalSession},
    viewport::{CardRows, KeyBubbling},
};
use tick_protocol::{INVALID_PARAMS, TOOL_FAILED};
use tick_provider::error::{Error, Result};
use tick_relay::frame;
use tick_sdk::stream::{InboundFrame, RpcError, TickStream, ToolRequest};
use tokio::{
    io::AsyncWriteExt,
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::mpsc,
    time::Instant,
};

use crate::{
    DEVELOPMENT_INSTALL, EXTENSION_IDS, EXTENSION_STORE_URL, EXTENSION_VERSION, HOST_NAME,
    catalog::{BROWSERS_TOOL, Catalog, SHOW_BROWSER_TOOL, STATUS_TOOL, USE_BROWSER_TOOL},
    is_outdated,
    last_browser::LastBrowser,
    registration,
    relay::{self, BrowserInfo, BrowserState, CallResult, FromHost, HostHello, ToHost},
    socket::{self, Unreachable},
    view::{self, View},
    work::{Mark, TabWork},
};

/// How long a relayed call waits for the extension: inside the host's 60 seconds for a `tick/call`,
/// so the Agent learns what happened from the Tick rather than from the host giving up.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(55);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Messages from the native hosts waiting for the Tick's loop.
const INBOUND_CAPACITY: usize = 64;
/// How often the Tick looks for browsers: connecting to a local socket costs next to nothing, so it
/// learns soon that one opened.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a refused Tick waits before it tries again, so a refusal is not repeated every second.
const REFUSED_RETRY: Duration = Duration::from_secs(10);
/// How long after the first browser the others have to connect, so that one is not taken for the
/// only one because it answered first.
const SETTLE_TIME: Duration = Duration::from_millis(500);
/// How long `use_browser` waits for the session to open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Where the user answers an approval, as the page says it.
const APPROVAL_PLACE: &str = "Tickloop Code";
/// How long the extension has to answer that the user asked to see a tab, with an `update`; a tab
/// missing from one that comes later went for another reason.
const SHOW_TAB_ANSWER: Duration = Duration::from_secs(3);
/// How long the card shows a notice.
const NOTICE_TIME: Duration = Duration::from_secs(5);
/// The room a call leaves for the session the native host adds to it.
const SESSION_ROOM: usize = 1024;
/// How long the Tick waits for an extension before its state says the wait has run long, so an
/// Agent waiting for the connection hears that and can ask the user. The extension tries again at
/// most 30 seconds apart.
pub const LONG_WAIT: Duration = Duration::from_secs(60);
/// What the state says once no extension has connected for `LONG_WAIT`.
const LONG_WAIT_NOTE: &str = "No extension has connected for over a minute: Chrome, Chromium or Edge may not be open, the Tickloop extension may not be installed or enabled in it, or it is between tries, which come at most 30 seconds apart; opening the extension's side panel tries at once.";

/// What the state says while the user has to choose a browser.
const CHOOSE_HINT: &str = "Several browsers are connected and none was chosen. Ask the user which one to use, naming each by its label, then call use_browser with its id and label. When the user cannot tell them apart, show_browser has one show its label in its own window.";
/// What the state says once the browser in use went away.
const LOST_HINT: &str = "The browser this Chat uses went away. Tell the user, and stop working in the browser; the Tick goes on in it by itself once it is open again. Use another browser only when the user says so, with use_browser.";

/// The optional request in which Tickloop tells a Tick the title of the Chat that opened it and
/// whether calls to it wait for the user's approval, after initialization and whenever they change
/// (Tick protocol, Section 9). A host that does not send it leaves the session named by its
/// directory.
const CHAT_METHOD: &str = "tick/chat";

/// The answer to one `tick/call`, by its request id.
pub type Answer = (Value, std::result::Result<Value, RpcError>);

/// The session a Tick opens: one Tick Instance, named by Tickhost's instance identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub title: String,
}

impl Session {
    /// The session of a Tick with the instance identity `instance` (`TICKLOOP_INSTANCE_ID`), run in
    /// `directory` as process `pid`. A Tick run in a terminal has no instance identity and is named
    /// by its process. The title is the directory's name, or else the identity's short form; the
    /// title of the Chat that opened the Tick comes later, from `tick/chat`.
    pub fn new(instance: Option<&str>, directory: Option<&Path>, pid: u32) -> Self {
        let id = match instance
            .map(str::trim)
            .filter(|instance| !instance.is_empty())
        {
            Some(instance) => relay::shorten(instance, relay::MAX_SESSION_CHARS),
            None => format!("terminal:{pid}"),
        };
        let title = directory
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                let short = id.split_once(':').map_or(id.as_str(), |(_, rest)| rest);
                short.chars().take(8).collect()
            });
        Self {
            id,
            title: relay::shorten(&title, relay::MAX_SESSION_TITLE_CHARS),
        }
    }

    /// This process's session.
    pub fn current() -> Self {
        Self::new(
            std::env::var("TICKLOOP_INSTANCE_ID").ok().as_deref(),
            std::env::current_dir().ok().as_deref(),
            std::process::id(),
        )
    }
}

/// The Tick's session, where it looks for browsers and how the native messaging host is registered.
#[derive(Clone, Debug)]
pub struct Setup {
    pub session: Session,
    pub socket_directory: PathBuf,
    pub registration: std::result::Result<Vec<registration::Entry>, String>,
}

/// Where the Tick stands with the browsers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    /// No browser is connected.
    Waiting,
    /// A browser connected and has not said who it is, or the session is being opened.
    Connecting,
    /// Several browsers are connected, and the user has to choose one.
    Choose,
    /// The session is open, in an extension of this version.
    Connected { version: String },
    /// The browser in use went away.
    Lost,
    /// A host or the Tick refused the other side, for `message`.
    Refused { message: String },
}

impl Connection {
    fn name(&self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Connecting => "connecting",
            Self::Choose => "choose",
            Self::Connected { .. } => "connected",
            Self::Lost => "lost",
            Self::Refused { .. } => "refused",
        }
    }
}

/// What the card tells the user for a moment about something they did in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The tab they asked to see is gone.
    TabGone,
    /// The browser did not answer, as an extension that cannot show a tab does not.
    TabNotShown,
}

/// The tab the user asked to see, and until when the extension's answer is awaited.
struct Showing {
    tab: i64,
    until: Instant,
    is_answered: bool,
}

/// A `tick/call` relayed to the extension and not answered yet.
struct InFlight {
    request: Value,
    /// The tab it works in, when it names one or the Agent had a current one.
    tab: Option<i64>,
    tool: String,
    mutates: bool,
    deadline: Instant,
}

/// A connection to the native host of one browser.
struct Link {
    generation: u64,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    /// Who the browser is, once its host said so.
    browser: Option<BrowserInfo>,
}

/// The browser the Tick uses.
struct InUse {
    id: String,
    /// What it is called, as it was when it was last connected.
    label: String,
    /// The user chose it, or the session was open in it: from then on the Tick uses no other one
    /// by itself.
    is_kept: bool,
    stage: Stage,
}

/// Where the session stands in the browser in use, whose socket has the number `slot`.
enum Stage {
    Gone,
    Opening { slot: usize },
    Open { slot: usize, version: String },
    Refused { slot: usize, message: String },
}

/// A `use_browser` call, answered once the session is open in the browser it chose.
struct Choosing {
    request: Value,
    deadline: Instant,
    /// Why the choice could not be written down.
    unwritten: Option<String>,
}

/// A browser as the Agent and the card tell it from the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub id: String,
    pub label: String,
    pub in_use: bool,
    pub last_chosen: bool,
    #[serde(skip)]
    slot: usize,
    #[serde(skip)]
    is_outdated: bool,
}

/// What the Tick knows of the browsers and the calls it relays. The loop hands it what arrives and
/// sends the answers it returns.
pub struct Browser {
    catalog: Catalog,
    setup: Setup,
    last: LastBrowser,
    /// The connections to the browsers' native hosts, by the number of their sockets.
    links: BTreeMap<usize, Link>,
    /// Why a socket that is served is not used, by its number.
    refusals: BTreeMap<usize, String>,
    /// Until when a socket that refused, or was refused, is left alone.
    held_off: BTreeMap<usize, Instant>,
    /// When to look at the sockets again.
    look_at: Instant,
    in_use: Option<InUse>,
    /// Since when a browser said who it is while none is in use.
    found_at: Option<Instant>,
    /// Several browsers are connected, and the user has to choose.
    must_choose: bool,
    choosing: Option<Choosing>,
    state: BrowserState,
    calls: HashMap<u64, InFlight>,
    next_call: u64,
    /// The tabs the calls work in, for the card to mark.
    work: TabWork,
    showing: Option<Showing>,
    /// What the card tells the user, and until when.
    notice: Option<(Notice, Instant)>,
    /// Since when the Tick waits for its first browser; none once one served it.
    waiting_since: Option<Instant>,
    /// No extension served the Tick for `LONG_WAIT` since `waiting_since`.
    long_wait: bool,
    /// The title of the Chat that opened the Tick, once Tickloop told it one.
    chat_title: Option<String>,
    /// A call to this Tick waits for the user's approval in Tickloop.
    awaits_approval: bool,
}

impl Browser {
    pub fn new(catalog: Catalog, setup: Setup, last: LastBrowser) -> Self {
        let now = Instant::now();
        Self {
            catalog,
            setup,
            last,
            links: BTreeMap::new(),
            refusals: BTreeMap::new(),
            held_off: BTreeMap::new(),
            look_at: now,
            in_use: None,
            found_at: None,
            must_choose: false,
            choosing: None,
            state: BrowserState::default(),
            calls: HashMap::new(),
            next_call: 1,
            work: TabWork::default(),
            showing: None,
            notice: None,
            waiting_since: Some(now),
            long_wait: false,
            chat_title: None,
            awaits_approval: false,
        }
    }

    /// Tickloop told the Tick of its Chat: its title, and whether a call to this Tick waits for an
    /// approval there. The native host hears a change at once when the session is open, and both
    /// again with every session.
    fn chat(&mut self, chat: ChatNews) {
        if let Some(title) = chat.title.as_deref().and_then(relay::chat_title)
            && self.chat_title.as_ref() != Some(&title)
        {
            self.send(&ToHost::ChatTitle { chat_title: &title });
            self.chat_title = Some(title);
        }
        if self.awaits_approval != chat.awaits_approval {
            self.awaits_approval = chat.awaits_approval;
            if self.awaits_approval {
                self.work.clear();
            }
            if matches!(self.stage(), Some(Stage::Open { .. })) {
                self.tell_waiting();
            }
        }
    }

    fn tell_waiting(&self) {
        self.send(&ToHost::Waiting {
            place: self.awaits_approval.then_some(APPROVAL_PLACE),
        });
    }

    fn stage(&self) -> Option<&Stage> {
        self.in_use.as_ref().map(|in_use| &in_use.stage)
    }

    pub fn connection(&self) -> Connection {
        match self.stage() {
            Some(Stage::Gone) => Connection::Lost,
            Some(Stage::Opening { .. }) => Connection::Connecting,
            Some(Stage::Open { version, .. }) => Connection::Connected {
                version: version.clone(),
            },
            Some(Stage::Refused { message, .. }) => Connection::Refused {
                message: message.clone(),
            },
            None if self.must_choose => Connection::Choose,
            None if !self.links.is_empty() => Connection::Connecting,
            None => match self.refusals.values().next() {
                Some(message) => Connection::Refused {
                    message: message.clone(),
                },
                None => Connection::Waiting,
            },
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.stage(), Some(Stage::Open { .. }))
    }

    pub fn state(&self) -> &BrowserState {
        &self.state
    }

    /// What the browser in use is called.
    pub fn label(&self) -> Option<&str> {
        self.in_use.as_ref().map(|in_use| in_use.label.as_str())
    }

    /// The browsers connected now, each by a label of its own.
    pub fn browsers(&self) -> Vec<Listed> {
        /// How much of their ids tells two browsers of the same name apart.
        const ID_END_CHARS: usize = 4;
        let connected: Vec<(usize, &BrowserInfo)> = self
            .links
            .iter()
            .filter_map(|(&slot, link)| Some((slot, link.browser.as_ref()?)))
            .collect();
        connected
            .iter()
            .map(|&(slot, browser)| {
                let mut label = browser.label();
                let alike = connected.iter().filter(|(_, other)| other.label() == label);
                if alike.count() > 1 {
                    let length = browser.id.chars().count();
                    let end = browser.id.chars().skip(length.saturating_sub(ID_END_CHARS));
                    label = format!("{label} · {}", end.collect::<String>());
                }
                Listed {
                    id: browser.id.clone(),
                    label,
                    in_use: self
                        .in_use
                        .as_ref()
                        .is_some_and(|in_use| in_use.id == browser.id),
                    last_chosen: self.last.id() == Some(browser.id.as_str()),
                    slot,
                    is_outdated: is_outdated(&browser.extension_version),
                }
            })
            .collect()
    }

    /// How the card marks the row of `tab` at `now`, while the Agent works in it.
    pub fn mark(&self, tab: i64, now: Instant) -> Option<Mark> {
        self.work.mark(tab, now)
    }

    /// What the card tells the user at `now`.
    pub fn notice(&self, now: Instant) -> Option<Notice> {
        self.notice
            .filter(|(_, until)| now < *until)
            .map(|(notice, _)| notice)
    }

    /// When what the card shows changes next after `now` by the time alone.
    pub fn next_redraw(&self, now: Instant) -> Option<Instant> {
        let notice_ends = self
            .notice
            .map(|(_, until)| until)
            .filter(|&until| until > now);
        self.work
            .next_change(now)
            .into_iter()
            .chain(notice_ends)
            .min()
    }

    pub fn setup(&self) -> &Setup {
        &self.setup
    }

    /// Whether a `tick/call` is still to be answered.
    pub fn has_calls(&self) -> bool {
        !self.calls.is_empty() || self.choosing.is_some()
    }

    /// Whether the Tick holds the connection `generation`.
    pub fn holds(&self, generation: u64) -> bool {
        self.slot_of(generation).is_some()
    }

    fn slot_of(&self, generation: u64) -> Option<usize> {
        self.links
            .iter()
            .find(|(_, link)| link.generation == generation)
            .map(|(&slot, _)| slot)
    }

    /// When to look for browsers again.
    pub fn next_look(&self) -> Instant {
        self.look_at
    }

    /// The numbers of the sockets to connect to at `now`: those the Tick has no connection to.
    pub fn look(&mut self, now: Instant) -> Vec<usize> {
        self.look_at = now + LOOK_INTERVAL;
        self.held_off.retain(|_, until| *until > now);
        socket::SLOTS
            .filter(|slot| !self.links.contains_key(slot) && !self.held_off.contains_key(slot))
            .collect()
    }

    /// The socket numbered `slot` could not be connected to at `now`. A refusal shown for it gives
    /// way when nothing serves it any more.
    pub fn unreachable(&mut self, slot: usize, reason: Unreachable, now: Instant) {
        match reason {
            Unreachable::Refused(message) => {
                let message = relay::shorten(&message, relay::MAX_MESSAGE_CHARS);
                self.refusals.insert(slot, message);
            }
            Unreachable::Absent => {
                self.refusals.remove(&slot);
                if matches!(self.stage(), Some(Stage::Refused { slot: refused, .. }) if *refused == slot)
                {
                    self.leave(now);
                }
            }
        }
    }

    /// Takes the connection `generation` to the socket numbered `slot`, which `outbound` writes to.
    /// Nothing is sent before its host said which browser it is.
    pub fn link(&mut self, slot: usize, generation: u64, outbound: mpsc::UnboundedSender<Vec<u8>>) {
        self.links.insert(
            slot,
            Link {
                generation,
                outbound,
                browser: None,
            },
        );
    }

    /// The connection `generation` ended at `now`. When it was the browser in use, its tools go and
    /// every call it had not answered fails.
    pub fn unlink(&mut self, generation: u64, now: Instant) -> Vec<Answer> {
        let Some(slot) = self.slot_of(generation) else {
            return Vec::new();
        };
        self.links.remove(&slot);
        let was_used = self.uses(slot);
        let answers = if was_used {
            self.end_session("disconnected", "disconnected")
        } else {
            Vec::new()
        };
        if was_used {
            self.leave(now);
        } else {
            self.settle(now);
        }
        answers
    }

    /// Whether the session is open, or being opened, on the socket numbered `slot`.
    fn uses(&self, slot: usize) -> bool {
        matches!(self.stage(), Some(Stage::Opening { slot: used } | Stage::Open { slot: used, .. }) if *used == slot)
    }

    /// The browser in use is not there any more: the Tick waits for it, or looks for any when its
    /// session was never open and the user did not choose it.
    fn leave(&mut self, now: Instant) {
        match &mut self.in_use {
            Some(in_use) if in_use.is_kept => in_use.stage = Stage::Gone,
            _ => self.in_use = None,
        }
        self.settle(now);
    }

    /// Takes a browser to use, while none is in use: the one the user chose last, as soon as it is
    /// connected, or else the only one, once every host said who its browser is and `SETTLE_TIME`
    /// passed since the first did.
    fn settle(&mut self, now: Instant) {
        if self.in_use.is_some() {
            return;
        }
        let browsers = self.browsers();
        if let Some(last) = browsers.iter().find(|browser| browser.last_chosen) {
            self.open(last, false);
            return;
        }
        if browsers.is_empty() {
            self.found_at = None;
            self.must_choose = false;
            return;
        }
        let found_at = *self.found_at.get_or_insert(now);
        if browsers.len() < self.links.len() || now < found_at + SETTLE_TIME {
            return;
        }
        match browsers.as_slice() {
            [only] => self.open(only, false),
            _ => self.must_choose = true,
        }
    }

    /// Opens the session in `browser`, which is in use from now on.
    fn open(&mut self, browser: &Listed, is_kept: bool) {
        self.found_at = None;
        self.must_choose = false;
        self.refusals.remove(&browser.slot);
        self.in_use = Some(InUse {
            id: browser.id.clone(),
            label: browser.label.clone(),
            is_kept,
            stage: Stage::Opening { slot: browser.slot },
        });
        let session = &self.setup.session;
        self.send(&ToHost::Open {
            protocol: relay::PROTOCOL,
            session: &session.id,
            title: &session.title,
            chat_title: self.chat_title.as_deref(),
        });
    }

    /// The session ended in the browser in use, which `how` says: the extension's tools go and the
    /// calls it had not answered fail.
    fn end_session(&mut self, how: &str, code: &str) -> Vec<Answer> {
        self.catalog.withdraw();
        self.state = BrowserState::default();
        self.work.clear();
        self.showing = None;
        let chosen = self.choosing.take().map(|choosing| {
            let message = format!("the browser {how} before the session was open in it");
            (
                choosing.request,
                Err(RpcError::new(TOOL_FAILED, message).with_data(json!({"code": code}))),
            )
        });
        let calls: Vec<_> = self.calls.drain().map(|(_, call)| call).collect();
        calls
            .into_iter()
            .map(|call| unanswered(call, how, code))
            .chain(chosen)
            .collect()
    }

    /// Handles one message from a native host on the connection `generation`.
    pub fn receive(&mut self, generation: u64, message: &[u8], now: Instant) -> Vec<Answer> {
        let Some(slot) = self.slot_of(generation) else {
            return Vec::new();
        };
        let message = match relay::parse_from_host(message) {
            Ok(Some(message)) => message,
            Ok(None) => return Vec::new(),
            Err(error) => {
                return self.refuse(slot, format!("the native host sent {error}"), now);
            }
        };
        match message {
            FromHost::Browser(browser) => {
                self.found(slot, browser, now);
                Vec::new()
            }
            FromHost::Refused { message, .. } => self.refuse(slot, message, now),
            // The rest is a session's, which only the browser in use has.
            _ if !self.uses(slot) => Vec::new(),
            FromHost::Hello(hello) => self.opened(slot, hello, now),
            FromHost::Update(state) => {
                self.update(state, now);
                Vec::new()
            }
            FromHost::Result(result) => self.result(result, now).into_iter().collect(),
        }
    }

    /// The host on the socket numbered `slot` said who its browser is.
    fn found(&mut self, slot: usize, browser: BrowserInfo, now: Instant) {
        if let Some(link) = self.links.get_mut(&slot) {
            link.browser = Some(browser);
        }
        self.refusals.remove(&slot);
        // One browser's name can change what another one is called.
        let listed = self.browsers();
        let Some(in_use) = &mut self.in_use else {
            return self.settle(now);
        };
        let Some(used) = listed.iter().find(|browser| browser.in_use) else {
            return;
        };
        in_use.label = used.label.clone();
        if matches!(in_use.stage, Stage::Gone | Stage::Refused { .. }) {
            let is_kept = in_use.is_kept;
            self.open(used, is_kept);
        }
    }

    /// The session is open in the browser on the socket numbered `slot`, or its extension replaced
    /// its catalog.
    fn opened(&mut self, slot: usize, hello: HostHello, now: Instant) -> Vec<Answer> {
        let version = hello.version();
        let browser = self.in_use.as_ref().map_or("", |in_use| in_use.id.as_str());
        if let Err(error) = self.catalog.serve(browser, hello.catalog, hello.guidance) {
            return self.refuse(slot, format!("the extension's catalog: {error}"), now);
        }
        let was_open = self.is_connected();
        if let Some(in_use) = &mut self.in_use {
            in_use.stage = Stage::Open { slot, version };
            in_use.is_kept = true;
        }
        self.waiting_since = None;
        self.long_wait = false;
        if !was_open && self.awaits_approval {
            self.tell_waiting();
        }
        self.choosing
            .take()
            .map(|choosing| (choosing.request, Ok(self.chosen(choosing.unwritten))))
            .into_iter()
            .collect()
    }

    /// What `use_browser` answers once the session is open in the browser it chose.
    fn chosen(&self, unwritten: Option<String>) -> Value {
        let mut answer = json!({"browser": self.used(), "connection": self.connection().name()});
        if let Some(error) = unwritten {
            answer["note"] = json!(format!(
                "The choice holds for this Chat and could not be kept for later ones: {error}"
            ));
        }
        answer
    }

    /// The browser in use, as the state names it.
    fn used(&self) -> Value {
        match &self.in_use {
            Some(in_use) => json!({"id": in_use.id, "label": in_use.label}),
            None => Value::Null,
        }
    }

    fn update(&mut self, state: BrowserState, now: Instant) {
        if let Some(showing) = &mut self.showing {
            if state.tabs.iter().any(|open| open.id == showing.tab) {
                showing.is_answered = true;
            } else {
                self.showing = None;
                self.notice = Some((Notice::TabGone, now + NOTICE_TIME));
            }
        }
        self.state = state.bounded();
    }

    fn result(&mut self, result: CallResult, now: Instant) -> Option<Answer> {
        let call = self.calls.remove(&result.id)?;
        let answer = if result.ok {
            Ok(result.result)
        } else {
            let error = result.error.unwrap_or(relay::CallError {
                message: format!("{} failed without saying why", call.tool),
                code: None,
            });
            let failure = RpcError::new(TOOL_FAILED, error.message);
            Err(match error.code {
                Some(code) => failure.with_data(json!({"code": code})),
                None => failure,
            })
        };
        if let Some(tab) = call.tab {
            self.work.end(tab, now);
        }
        Some((call.request, answer))
    }

    /// Answers a `tick/call` whose revision the stream already checked: the Tick's own tools here,
    /// any extension tool by relaying it. `None` when the answer comes later.
    pub fn call(&mut self, request: ToolRequest, now: Instant) -> Option<Answer> {
        let id = request.id.clone();
        let answer = match request.tool.as_str() {
            STATUS_TOOL if !self.catalog.serves_extension() => Ok(self.status()),
            BROWSERS_TOOL => Ok(json!({"browsers": self.browsers()})),
            SHOW_BROWSER_TOOL => self.show_browser(&request.args),
            USE_BROWSER_TOOL => self.use_browser(request, now).transpose()?,
            _ => Err(self.relay(request, now).err()?),
        };
        Some((id, answer))
    }

    /// The connected browser the Agent names by `id`.
    fn connected_browser(&self, id: &str) -> std::result::Result<Listed, RpcError> {
        self.browsers()
            .into_iter()
            .find(|browser| browser.id == id)
            .ok_or_else(|| {
                let id = relay::shorten(id, relay::MAX_SESSION_CHARS);
                RpcError::new(
                    TOOL_FAILED,
                    format!("no browser with the id {id:?} is connected; `{BROWSERS_TOOL}` lists those that are"),
                )
                .with_data(json!({"code": "not_connected"}))
            })
    }

    /// Has a browser show which one it is, without a session in it.
    fn show_browser(&self, args: &Value) -> std::result::Result<Value, RpcError> {
        let browser = match browser_argument(args)? {
            Some(id) => self.connected_browser(id)?,
            None => self
                .browsers()
                .into_iter()
                .find(|browser| browser.in_use)
                .ok_or_else(|| {
                    RpcError::new(
                        TOOL_FAILED,
                        "no browser is in use; name one of those connected by its id",
                    )
                    .with_data(json!({"code": "not_connected"}))
                })?,
        };
        self.send_to(
            browser.slot,
            &ToHost::ShowName {
                label: &browser.label,
            },
        );
        let mut answer = json!({"shown": {"id": browser.id, "label": browser.label}});
        if browser.is_outdated {
            answer["note"] =
                json!("The extension in this browser is outdated and may not show its name.");
        }
        Ok(answer)
    }

    /// Uses the browser the user chose from now on: `None` when the answer comes once the session
    /// is open there.
    fn use_browser(
        &mut self,
        request: ToolRequest,
        now: Instant,
    ) -> std::result::Result<Option<Value>, RpcError> {
        let (Some(id), Some(label)) = (
            browser_argument(&request.args)?,
            request.args.get("label").and_then(Value::as_str),
        ) else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "{USE_BROWSER_TOOL} needs browser, the id of one, and label, what it is called"
                ),
            ));
        };
        if self.has_calls() {
            return Err(RpcError::new(
                TOOL_FAILED,
                "a call is still running in the browser in use; choose another one when it is done",
            )
            .with_data(json!({"code": "busy"})));
        }
        let browser = self.connected_browser(id)?;
        // Who allowed the call went by the label, so it must be this browser's.
        if label.trim() != browser.label {
            return Err(RpcError::new(
                TOOL_FAILED,
                format!(
                    "the browser with this id is called {:?}, not as the call names it, so nothing was done; call again with that label if it is the one the user chose",
                    browser.label
                ),
            )
            .with_data(json!({"code": "label_mismatch"})));
        }
        let unwritten = self
            .last
            .choose(&browser.id)
            .err()
            .map(|error| error.to_string());
        if self.uses(browser.slot) {
            if let Some(in_use) = &mut self.in_use {
                in_use.is_kept = true;
            }
            if self.is_connected() {
                return Ok(Some(self.chosen(unwritten)));
            }
        } else {
            // Letting the connection go closes the session in the browser used before.
            if let Some(slot) = self.used_slot() {
                self.links.remove(&slot);
            }
            self.end_session("was left for another one", "disconnected");
            self.open(&browser, true);
        }
        self.choosing = Some(Choosing {
            request: request.id,
            deadline: now + OPEN_TIMEOUT,
            unwritten,
        });
        Ok(None)
    }

    /// Relays a call to the extension, which answers it later.
    fn relay(&mut self, request: ToolRequest, now: Instant) -> std::result::Result<(), RpcError> {
        let Some(tool) = self.catalog.extension_tool(&request.tool) else {
            return Err(RpcError::unknown_tool(&request.tool));
        };
        let id = self.next_call;
        // The call is written now, so all of the Tick's time for it is left. The deadline on the
        // wall clock, which the browser on this machine shares, also covers the time the call
        // spends on its way to the extension, which can be seconds while the browser is starved
        // of CPU.
        let message = ToHost::Call {
            id,
            tool: &tool.name,
            args: &request.args,
            timeout_ms: u64::try_from(CALL_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            deadline_ms: unix_ms(SystemTime::now() + CALL_TIMEOUT),
        }
        .to_vec();
        // The host adds the session before it passes the call on, within the extension's limit.
        let frame = frame::encode(&message, frame::TO_EXTENSION_MAX_BYTES - SESSION_ROOM)
            .map_err(|error| RpcError::new(INVALID_PARAMS, error.to_string()))?;
        if !self.queue(self.used_slot(), frame) {
            return Err(RpcError::new(
                TOOL_FAILED,
                "the browser extension is not connected; nothing was sent",
            )
            .with_data(json!({"code": "disconnected"})));
        }
        self.next_call += 1;
        let tab = request
            .args
            .get("tab_id")
            .and_then(Value::as_i64)
            .or_else(|| self.state.active_tab().map(|tab| tab.id));
        if let Some(tab) = tab {
            self.work.begin(tab, now);
        }
        self.calls.insert(
            id,
            InFlight {
                request: request.id,
                tab,
                tool: tool.name,
                mutates: tool.mutates,
                deadline: now + CALL_TIMEOUT,
            },
        );
        Ok(())
    }

    /// When something next runs out of time: a call, a choice, the wait for a browser, the time
    /// browsers have to connect before one is taken, or the answer on a tab.
    pub fn next_deadline(&self) -> Option<Instant> {
        let long_wait = self
            .waiting_since
            .filter(|_| !self.long_wait)
            .map(|since| since + LONG_WAIT);
        let is_settling = self.in_use.is_none()
            && !self.must_choose
            && self.links.values().all(|link| link.browser.is_some());
        let settled = self
            .found_at
            .filter(|_| is_settling)
            .map(|found_at| found_at + SETTLE_TIME);
        self.calls
            .values()
            .map(|call| call.deadline)
            .chain(self.choosing.as_ref().map(|choosing| choosing.deadline))
            .chain(self.showing.as_ref().map(|showing| showing.until))
            .chain(long_wait)
            .chain(settled)
            .min()
    }

    /// Does what is due by `now`: fails every call that ran out of time, notes a wait for a browser
    /// that has run long, and takes a browser once those there are have connected.
    pub fn expire(&mut self, now: Instant) -> Vec<Answer> {
        if let Some(since) = self.waiting_since
            && now >= since + LONG_WAIT
        {
            self.long_wait = true;
        }
        if let Some(showing) = self.showing.take_if(|showing| showing.until <= now)
            && !showing.is_answered
        {
            self.notice = Some((Notice::TabNotShown, now + NOTICE_TIME));
        }
        self.settle(now);
        let chosen = self
            .choosing
            .take_if(|choosing| choosing.deadline <= now)
            .map(|choosing| {
                let message = format!(
                    "the browser did not open the session within {} seconds; the Tick goes on trying",
                    OPEN_TIMEOUT.as_secs()
                );
                (
                    choosing.request,
                    Err(RpcError::new(TOOL_FAILED, message)
                        .with_data(json!({"code": "timed_out"}))),
                )
            });
        let expired: Vec<u64> = self
            .calls
            .iter()
            .filter(|(_, call)| call.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        let calls: Vec<_> = expired
            .into_iter()
            .filter_map(|id| self.calls.remove(&id))
            .collect();
        for tab in calls.iter().filter_map(|call| call.tab) {
            self.work.end(tab, now);
        }
        let how = format!("did not answer within {} seconds", CALL_TIMEOUT.as_secs());
        calls
            .into_iter()
            .map(|call| unanswered(call, &how, "timed_out"))
            .chain(chosen)
            .collect()
    }

    /// Asks the extension to stop what it is doing for this session; false when none is connected.
    pub fn stop(&mut self) -> bool {
        let sent = self.is_connected() && self.send(&ToHost::Stop);
        if sent {
            self.work.clear();
        }
        sent
    }

    /// The user asked at `now` to see `tab` in the browser. The tab the Agent works in stays the
    /// same; the extension answers with an `update`, which no longer has a tab that is gone.
    pub fn show_tab(&mut self, tab: i64, now: Instant) {
        self.notice = None;
        if self.is_connected() && self.send(&ToHost::ShowTab { tab_id: tab }) {
            self.showing = Some(Showing {
                tab,
                until: now + SHOW_TAB_ANSWER,
                is_answered: false,
            });
        }
    }

    /// The version of the extension in use, when it is outdated.
    pub fn outdated_version(&self) -> Option<&str> {
        match self.stage() {
            Some(Stage::Open { version, .. }) if is_outdated(version) => Some(version),
            _ => None,
        }
    }

    /// The Tick's state: the connection, and once the extension is connected its version, its tabs
    /// and what waits for the user.
    pub fn data(&self) -> Value {
        let connection = self.connection();
        let mut data = json!({"connection": connection.name()});
        match &connection {
            Connection::Waiting => {
                data["hint"] = if self.long_wait {
                    data["long_wait"] = json!(true);
                    json!(relay::shorten(
                        &format!("{LONG_WAIT_NOTE} {}", hint(&self.setup)),
                        2 * relay::MAX_MESSAGE_CHARS
                    ))
                } else {
                    json!(hint(&self.setup))
                };
                if let Some(url) = EXTENSION_STORE_URL {
                    data["install_url"] = json!(url);
                }
            }
            Connection::Connecting => (),
            Connection::Choose => {
                data["browsers"] = json!(self.browsers());
                data["hint"] = json!(CHOOSE_HINT);
            }
            Connection::Connected { version } => {
                data["browser"] = self.used();
                data["extension_version"] = json!(version);
                if let Some(version) = self.outdated_version() {
                    data["extension_outdated"] = json!(outdated_note(version));
                }
                data["tabs"] = json!(self.state.tabs);
                data["pending"] = json!(self.state.pending);
                if let Some(event) = &self.state.last_event {
                    data["last_event"] = json!(event);
                }
                if let Some(label) = &self.state.label {
                    data["label"] = json!(label);
                }
                if let Some(color) = &self.state.group_color {
                    data["group_color"] = json!(color);
                }
            }
            Connection::Lost => {
                data["browser"] = self.used();
                data["browsers"] = json!(self.browsers());
                data["hint"] = json!(LOST_HINT);
            }
            Connection::Refused { message } => data["error"] = json!(message),
        }
        data
    }

    /// What the `status` query answers.
    pub fn status(&self) -> Value {
        let mut status = status_report(&self.setup);
        let connection = self.connection();
        status["session"] = json!(self.setup.session.id);
        status["title"] = json!(self.setup.session.title);
        status["connection"] = json!(connection.name());
        if let Connection::Refused { message } = connection {
            status["error"] = json!(message);
        }
        status
    }

    /// Lets the connection to the socket numbered `slot` go for `message` and tries it again later.
    /// When it was the browser in use, its tools go and the calls in flight fail.
    fn refuse(&mut self, slot: usize, message: String, now: Instant) -> Vec<Answer> {
        // The reason can quote what the extension sent, which has no limit of its own.
        let message = relay::shorten(&message, relay::MAX_MESSAGE_CHARS);
        self.links.remove(&slot);
        self.held_off.insert(slot, now + REFUSED_RETRY);
        if !self.uses(slot) {
            self.refusals.insert(slot, message);
            self.settle(now);
            return Vec::new();
        }
        let chosen = self.choosing.take().map(|choosing| {
            let error = format!("the session was not opened in this browser: {message}");
            (
                choosing.request,
                Err(RpcError::new(TOOL_FAILED, error).with_data(json!({"code": "refused"}))),
            )
        });
        let mut answers = self.end_session("was refused", "disconnected");
        answers.extend(chosen);
        if let Some(in_use) = &mut self.in_use {
            in_use.stage = Stage::Refused { slot, message };
        }
        answers
    }

    /// The number of the socket the session is open on, or being opened.
    fn used_slot(&self) -> Option<usize> {
        match self.stage()? {
            Stage::Opening { slot } | Stage::Open { slot, .. } => Some(*slot),
            Stage::Gone | Stage::Refused { .. } => None,
        }
    }

    /// Sends `message` to the browser in use.
    fn send(&self, message: &ToHost<'_>) -> bool {
        self.used_slot()
            .is_some_and(|slot| self.send_to(slot, message))
    }

    fn send_to(&self, slot: usize, message: &ToHost<'_>) -> bool {
        frame::encode(&message.to_vec(), frame::TO_EXTENSION_MAX_BYTES)
            .is_ok_and(|frame| self.queue(Some(slot), frame))
    }

    fn queue(&self, slot: Option<usize>, frame: Vec<u8>) -> bool {
        slot.and_then(|slot| self.links.get(&slot))
            .is_some_and(|link| link.outbound.send(frame).is_ok())
    }
}

/// The `browser` a call names by its id, when it names one.
fn browser_argument(args: &Value) -> std::result::Result<Option<&str>, RpcError> {
    match args.get("browser") {
        None => Ok(None),
        Some(Value::String(id)) => Ok(Some(id)),
        Some(_) => Err(RpcError::new(
            INVALID_PARAMS,
            "browser must be the id of one, a string",
        )),
    }
}

/// The answer to a relayed call the extension never answered: one that may have changed the browser
/// has an unknown outcome and must not be repeated blindly.
fn unanswered(call: InFlight, how: &str, code: &str) -> Answer {
    let (message, code) = if call.mutates {
        (
            format!(
                "the browser extension {how} after {} was sent; whether it took effect is unknown. Read the page before deciding whether to try again, and do not repeat it blindly",
                call.tool
            ),
            "outcome_unknown",
        )
    } else {
        (
            format!(
                "the browser extension {how} before answering {}; call it again once the browser is connected",
                call.tool
            ),
            code,
        )
    };
    (
        call.request,
        Err(RpcError::new(TOOL_FAILED, message).with_data(json!({"code": code}))),
    )
}

/// What the state says of an extension of the outdated `version`: what is outdated and how the user
/// updates it.
fn outdated_note(version: &str) -> String {
    let update = match EXTENSION_STORE_URL {
        Some(_) => {
            "Chrome updates it by itself within hours; at once with Update in chrome://extensions, in Developer mode"
        }
        None => {
            "load the new build over the old one and press Reload on the extension in chrome://extensions"
        }
    };
    format!(
        "The Tickloop extension in this browser is version {version}, older than the {EXTENSION_VERSION} this Tick expects, so tools may be missing or behave as before. Tell the user when that gets in the way, and how to update it: {update}."
    )
}

/// What the user does to connect the browser, by how the registration went, after what opening the
/// Tick wrote in the browsers' directories.
pub fn hint(setup: &Setup) -> String {
    let mut notes: Vec<String> = setup
        .registration
        .iter()
        .flatten()
        .filter_map(|entry| {
            let manifest = entry.manifest.display();
            match &entry.status {
                registration::Status::Written => Some(format!(
                    "Registered the native messaging host for {} at {manifest}.",
                    entry.browser
                )),
                registration::Status::Replaced { previous_path } => Some(format!(
                    "Pointed {}'s native messaging host at {manifest} to this program; it named {} before.",
                    entry.browser,
                    previous_path.as_deref().unwrap_or("no program"),
                )),
                _ => None,
            }
        })
        .collect();
    notes.push(match &setup.registration {
        Err(error) => format!("The native messaging host could not be registered: {error}"),
        Ok(entries) if entries.is_empty() => "No Chrome, Chromium or Edge was found for this user; install one with the Tickloop extension, then open this Tick again.".into(),
        Ok(entries) => match entries.iter().find_map(|entry| match &entry.status {
            registration::Status::Failed { error } => Some((entry.browser, error)),
            _ => None,
        }) {
            Some((browser, error)) => {
                format!("Registering the native messaging host for {browser} failed: {error}")
            }
            None => "Open Chrome, Chromium or Edge with the Tickloop extension; it connects to this Tick by itself, usually within seconds.".into(),
        },
    });
    notes.push(match EXTENSION_STORE_URL {
        Some(url) => format!("If the extension is not installed, install it from {url}."),
        None => format!("If the extension is not installed, load it in {DEVELOPMENT_INSTALL}."),
    });
    relay::shorten(&notes.join(" "), 2 * relay::MAX_MESSAGE_CHARS)
}

/// Where the Tick connects and how the native messaging host is registered, as `status` reports it.
pub fn status_report(setup: &Setup) -> Value {
    json!({
        "socket_directory": setup.socket_directory,
        "host_name": HOST_NAME,
        "extension_ids": EXTENSION_IDS,
        "expected_extension_version": EXTENSION_VERSION,
        "registration": match &setup.registration {
            Ok(entries) => json!(entries),
            Err(error) => json!({"error": error}),
        },
    })
}

/// Runs the Browser Tick for its session, connecting to the sockets in `socket_directory`: in the
/// terminal its host gave it when hosted, or in this terminal.
pub async fn run(settings: &Settings, size: Option<Size>, socket_directory: PathBuf) -> Result<()> {
    let catalog = Catalog::default();
    let mut updates = TickStream::from_process(catalog.clone())?;
    let registration = match (std::env::home_dir(), registration::current_executable()) {
        (Some(home), Ok(executable)) => Ok(registration::register(&home, &executable)),
        (None, _) => Err("this user has no home directory".to_owned()),
        (_, Err(error)) => Err(format!("cannot find this program's path: {error}")),
    };
    let browser = Browser::new(
        catalog,
        Setup {
            session: Session::current(),
            socket_directory,
            registration,
        },
        LastBrowser::load(tick_packages::default_config_root().as_deref()),
    );
    let result = if updates.is_native() {
        let mut session = VisibleTerminalSession::enter(size)?;
        execute!(session.terminal.backend_mut(), Print(CLICKS_ON))?;
        let input = tick_market::terminal::visible_input_events()?;
        run_live(
            browser,
            settings,
            &mut session.terminal,
            input,
            &mut updates,
        )
        .await
    } else {
        let mut session = TerminalSession::enter_with_size(size)?;
        execute!(session.terminal.backend_mut(), Print(CLICKS_ON))?;
        let input = tick_market::terminal::input_events()?;
        run_live(
            browser,
            settings,
            &mut session.terminal,
            input,
            &mut updates,
        )
        .await
    };
    updates.close().await;
    result
}

async fn run_live<
    B: Backend + KeyBubbling + CardRows,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
>(
    mut browser: Browser,
    settings: &Settings,
    terminal: &mut Terminal<B>,
    mut input: S,
    updates: &mut TickStream,
) -> Result<()> {
    let mut requests = updates.take_requests();
    let mut requests_closed = false;
    let (inbound_sender, mut inbound) = mpsc::channel::<(u64, Option<Vec<u8>>)>(INBOUND_CAPACITY);
    let mut generation = 0;
    let mut sockets = socket::Client::new(browser.setup().socket_directory.clone());
    // The tasks reading the connections the Tick holds, so one it lets go is closed.
    let mut readers: HashMap<u64, tokio::task::AbortHandle> = HashMap::new();
    let mut view = View::default();
    let mut frames = tokio::time::interval(FRAME_INTERVAL);
    frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut redraw_at = None;
    publish(updates, &browser)?;
    loop {
        let deadline = browser.next_deadline();
        let look_at = browser.next_look();
        tokio::select! {
            // In this order, not at random: when the loop was held up (a busy machine) and both a
            // result that came in time and its call's deadline are ready, the result is taken
            // first, instead of the deadline failing the call it answers.
            biased;
            Some((link, message)) = inbound.recv() => {
                let now = Instant::now();
                let answers = match message {
                    Some(message) => browser.receive(link, &message, now),
                    None => browser.unlink(link, now),
                };
                for (id, answer) in answers {
                    updates.answer(id, answer);
                }
                dirty = true;
                if requests_closed && !browser.has_calls() { break; }
            }
            line = requests.next(), if !requests_closed => match line {
                None => {
                    requests_closed = true;
                    if !browser.has_calls() { break; }
                }
                Some(line) => {
                    if let Some((id, chat)) = chat_request(&line) {
                        let answer = chat.map(|chat| {
                            browser.chat(chat);
                            json!({})
                        });
                        updates.answer(id, answer);
                    } else if let Some(request) = updates.dispatch(line)
                        && let Some((id, answer)) = browser.call(request, Instant::now())
                    {
                        updates.answer(id, answer);
                    }
                    dirty = true;
                }
            },
            _ = tokio::time::sleep_until(look_at) => {
                let before = browser.connection();
                for slot in browser.look(Instant::now()) {
                    match sockets.connect(slot).await {
                        Err(reason) => browser.unreachable(slot, reason, Instant::now()),
                        Ok(stream) => {
                            generation += 1;
                            let (read_half, write_half) = stream.into_split();
                            let (outbound, queued) = mpsc::unbounded_channel();
                            tokio::spawn(write_host(write_half, queued));
                            let task = tokio::spawn(read_host(generation, read_half, inbound_sender.clone()));
                            readers.insert(generation, task.abort_handle());
                            browser.link(slot, generation, outbound);
                        }
                    }
                }
                dirty |= browser.connection() != before;
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                for (id, answer) in browser.expire(Instant::now()) {
                    updates.answer(id, answer);
                }
                dirty = true;
                if requests_closed && !browser.has_calls() { break; }
            }
            _ = frames.tick() => {
                let now = Instant::now();
                if dirty || redraw_at.is_some_and(|at| at <= now) {
                    view::render(terminal, &browser, &mut view, settings, now)?;
                    dirty = false;
                    redraw_at = browser.next_redraw(now);
                }
            }
            event = input.next() => {
                dirty = true;
                match event {
                    None => break,
                    Some(Err(error)) => return Err(error.into()),
                    Some(Ok(event)) if runtime::is_exit(&event) => break,
                    Some(Ok(Event::Resize(..))) => {
                        terminal.clear().map_err(|error| Error::usage(error.to_string()))?;
                    }
                    Some(Ok(event @ (Event::FocusGained | Event::FocusLost))) => {
                        view.focused = event == Event::FocusGained;
                        terminal.clear().map_err(|error| Error::usage(error.to_string()))?;
                    }
                    Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                        if let Some(name) = press(&mut view, &mut browser, &key, Instant::now()) {
                            terminal
                                .backend_mut()
                                .bubble(name)
                                .map_err(|error| Error::usage(error.to_string()))?;
                        }
                    }
                    Some(Ok(Event::Mouse(mouse)))
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
                    {
                        if let Some(tab) = view.tab_at(mouse.row) {
                            browser.show_tab(tab, Instant::now());
                        }
                    }
                    Some(Ok(_)) => (),
                }
            }
        }
        // A connection the Tick let go, as after a refusal, is closed on its reading side too.
        readers.retain(|&generation, task| {
            let is_held = browser.holds(generation);
            if !is_held {
                task.abort();
            }
            is_held
        });
        if !browser.is_connected() {
            view.stopped = false;
        }
        publish(updates, &browser)?;
    }
    if dirty {
        view::render(terminal, &browser, &mut view, settings, Instant::now())?;
    }
    Ok(())
}

/// What Tickloop tells the Tick of the Chat that opened it.
#[derive(Debug, PartialEq, Eq)]
struct ChatNews {
    /// None while the Chat has no title.
    title: Option<String>,
    /// A call to this Tick waits for the user's approval.
    awaits_approval: bool,
}

/// The request id of a `tick/chat` request in `line` and what it tells, or the error to answer a
/// malformed one with. `None` for every other line, which the stream dispatches: the SDK answers
/// methods it does not know with -32601, which tells Tickloop not to send it again.
fn chat_request(line: &InboundFrame) -> Option<(Value, std::result::Result<ChatNews, RpcError>)> {
    let InboundFrame::Line(line) = line else {
        return None;
    };
    if !line.contains(CHAT_METHOD) {
        return None;
    }
    let request: Value = serde_json::from_str(line).ok()?;
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || request.get("method").and_then(Value::as_str) != Some(CHAT_METHOD)
    {
        return None;
    }
    let id = request.get("id").filter(|id| !id.is_null())?.clone();
    let parameter = |pointer: &str| request.pointer(pointer).filter(|value| !value.is_null());
    let malformed = |problem: &str| Err(RpcError::new(INVALID_PARAMS, problem));
    let title = match parameter("/params/title") {
        None => None,
        Some(Value::String(title)) => Some(title.clone()),
        Some(_) => return Some((id, malformed("params.title of tick/chat must be a string"))),
    };
    let awaits_approval = match parameter("/params/waiting") {
        None => false,
        Some(waiting) => match waiting.get("calls").and_then(Value::as_u64) {
            Some(calls) => calls > 0,
            None => {
                return Some((
                    id,
                    malformed("params.waiting of tick/chat must count its calls"),
                ));
            }
        },
    };
    Some((
        id,
        Ok(ChatNews {
            title,
            awaits_approval,
        }),
    ))
}

/// Publishes the Tick's state. The state is bounded, but should it still be too large to send, the
/// connection alone goes out instead, so nothing the extension sends can end the Tick.
fn publish(updates: &mut TickStream, browser: &Browser) -> Result<()> {
    if updates.publish(browser.data()).is_err() {
        updates.publish(json!({
            "connection": browser.connection().name(),
            "error": "the Tick's state is too large to report",
        }))?;
    }
    Ok(())
}

/// Does what `key` does in the card, whether the user is in it or only looks at it, since the Agent
/// sends keys to cards the user is not in. The name of a key to hand on to the host, when the Tick
/// has no use for it.
fn press(
    view: &mut View,
    browser: &mut Browser,
    key: &crossterm::event::KeyEvent,
    now: Instant,
) -> Option<&'static str> {
    match key.code {
        KeyCode::Char('?') => view.help = !view.help,
        KeyCode::Backspace if view.help => view.help = false,
        KeyCode::Char('s') if !view.help => view.stopped = browser.stop(),
        KeyCode::Char(digit @ '1'..='9') => {
            if let Some(tab) = view.nth_tab(digit as usize - '1' as usize) {
                browser.show_tab(tab, now);
            }
        }
        // The Tick uses none of the keys that move between cards.
        _ => return bubbled_key_name(key),
    }
    None
}

/// The name a host knows `key` by when the Tick hands it on: the keys that move between cards.
fn bubbled_key_name(key: &crossterm::event::KeyEvent) -> Option<&'static str> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return None;
    }
    Some(match key.code {
        KeyCode::Esc => "esc",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Left => "left",
        KeyCode::Right => "right",
        KeyCode::Tab => "tab",
        KeyCode::BackTab => "backtab",
        _ => return None,
    })
}

/// `at` in milliseconds since the Unix epoch, as the extension reads a deadline.
fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Hands each message of the native host on the connection `link` to the loop, then its end.
async fn read_host(
    link: u64,
    mut reader: OwnedReadHalf,
    inbound: mpsc::Sender<(u64, Option<Vec<u8>>)>,
) {
    loop {
        let message = frame::read(&mut reader, frame::FROM_EXTENSION_MAX_BYTES)
            .await
            .ok()
            .flatten();
        let ended = message.is_none();
        if inbound.send((link, message)).await.is_err() || ended {
            return;
        }
    }
}

/// Writes the framed messages queued for the native host until the Tick lets the connection go.
async fn write_host(mut writer: OwnedWriteHalf, mut queued: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(frame) = queued.recv().await {
        if writer.write_all(&frame).await.is_err() {
            return;
        }
    }
    let _ = writer.shutdown().await;
}

#[cfg(test)]
mod tests {
    use tick_protocol::TickTool;

    use super::*;

    const SESSION: &str = "hosted:4kqY8bXc2RnT0mWv7sLpQe";

    fn browser() -> (Browser, Catalog) {
        let catalog = Catalog::default();
        let browser = Browser::new(
            catalog.clone(),
            Setup {
                session: Session::new(Some(SESSION), Some(Path::new("/work/ticks")), 1),
                socket_directory: PathBuf::from("/tmp/tick-browser-501"),
                registration: Ok(Vec::new()),
            },
            LastBrowser::default(),
        );
        (browser, catalog)
    }

    /// What the host of the browser `id` says of it; its user named it as its id.
    fn who(id: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "type": "browser", "id": id, "name": id, "product": "Chrome", "computer": "mini",
            "extension_version": "0.2.0",
        }))
        .unwrap()
    }

    /// Connects the browser `id` on the socket numbered `slot` as the connection `generation`.
    fn connect(
        browser: &mut Browser,
        slot: usize,
        generation: u64,
        id: &str,
        now: Instant,
    ) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let (outbound, queued) = mpsc::unbounded_channel();
        browser.link(slot, generation, outbound);
        assert!(browser.receive(generation, &who(id), now).is_empty());
        queued
    }

    /// Connects the one browser `work` as the connection `generation`, on which the session is
    /// being opened.
    fn opening(browser: &mut Browser, generation: u64) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let now = Instant::now();
        let queued = connect(browser, 1, generation, "work", now);
        browser.expire(now + SETTLE_TIME);
        queued
    }

    /// The native host's `hello` with the extension's `tools`.
    fn hello(tools: &[(&str, bool)]) -> Vec<u8> {
        let catalog: Vec<_> = tools
            .iter()
            .map(|(name, mutates)| TickTool {
                name: (*name).to_owned(),
                description: "A tool in the Agent's tab group.".to_owned(),
                input_schema: json!({"type": "object"}),
                mutates: *mutates,
            })
            .collect();
        serde_json::to_vec(&json!({
            "type": "hello",
            "extension_version": "0.2.0",
            "catalog": catalog,
        }))
        .unwrap()
    }

    fn update(tabs: &[Value]) -> Vec<u8> {
        serde_json::to_vec(&json!({"type": "update", "state": {"tabs": tabs}})).unwrap()
    }

    fn home() -> Value {
        home_tab("Home")
    }

    fn home_tab(title: &str) -> Value {
        json!({"id": 4, "title": title, "url": "https://example.com/", "active": true})
    }

    /// The user chooses the browser `browser`.
    fn choose(id: u64, browser: &str) -> ToolRequest {
        ToolRequest {
            id: json!(id),
            tool: USE_BROWSER_TOOL.to_owned(),
            args: json!({"browser": browser, "label": format!("mini · Chrome · {browser}")}),
        }
    }

    fn request(id: u64, tool: &str) -> ToolRequest {
        ToolRequest {
            id: json!(id),
            tool: tool.to_owned(),
            args: json!({"tab_id": 4}),
        }
    }

    /// The relay messages the Tick queued for the native host.
    fn sent(queued: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(frame) = queued.try_recv() {
            let length = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(length, frame.len() - 4);
            messages.push(serde_json::from_slice(&frame[4..]).unwrap());
        }
        messages
    }

    fn open() -> Value {
        json!({"type": "open", "protocol": 2, "session": SESSION, "title": "ticks"})
    }

    fn connected() -> (Browser, Catalog, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (mut browser, catalog) = browser();
        let mut queued = opening(&mut browser, 1);
        assert_eq!(sent(&mut queued), [open()]);
        let now = Instant::now();
        assert!(
            browser
                .receive(1, &hello(&[("read_page", false), ("computer", true)]), now)
                .is_empty()
        );
        assert!(browser.receive(1, &update(&[home()]), now).is_empty());
        (browser, catalog, queued)
    }

    #[test]
    fn a_session_is_named_by_its_instance_and_titled_by_its_directory() {
        assert_eq!(
            Session::new(Some(SESSION), Some(Path::new("/work/ticks")), 7),
            Session {
                id: SESSION.into(),
                title: "ticks".into()
            }
        );
        // Without a directory name, the identity's short form.
        assert_eq!(
            Session::new(Some(SESSION), Some(Path::new("/")), 7).title,
            "4kqY8bXc"
        );
        assert_eq!(Session::new(Some(SESSION), None, 7).title, "4kqY8bXc");
        // Run in a terminal, by its process.
        let terminal = Session::new(None, None, 4242);
        assert_eq!(
            (terminal.id.as_str(), terminal.title.as_str()),
            ("terminal:4242", "4242")
        );
        assert_eq!(Session::new(Some("  "), None, 9).id, "terminal:9");
        let long = Session::new(Some(&"x".repeat(500)), Some(Path::new(&"d".repeat(300))), 1);
        assert_eq!(long.id.chars().count(), relay::MAX_SESSION_CHARS);
        assert_eq!(long.title.chars().count(), relay::MAX_SESSION_TITLE_CHARS);
    }

    #[test]
    fn describe_offers_the_extensions_tools_only_while_the_host_serves_them() {
        let (mut browser, catalog) = browser();
        let waiting = catalog.descriptor();
        assert_eq!(browser.data()["connection"], "waiting");
        let (status_id, status) = browser
            .call(request(1, STATUS_TOOL), Instant::now())
            .unwrap();
        assert_eq!(status_id, 1);
        let status = status.unwrap();
        assert_eq!(status["connection"], "waiting");
        assert_eq!(status["session"], SESSION);
        assert_eq!(status["title"], "ticks");
        assert_eq!(status["socket_directory"], "/tmp/tick-browser-501");
        assert_eq!(status["expected_extension_version"], EXTENSION_VERSION);
        assert_eq!(status["host_name"], "ai.tickloop.browser");

        let mut queued = opening(&mut browser, 1);
        assert_eq!(sent(&mut queued), [open()]);
        assert_eq!(browser.data()["connection"], "connecting");
        assert_eq!(catalog.descriptor(), waiting);
        let now = Instant::now();
        browser.receive(1, &hello(&[("read_page", false)]), now);
        browser.receive(1, &update(&[home()]), now);
        let served = catalog.descriptor();
        assert_eq!(served.tools.len(), 4);
        assert_eq!(served.tools[0].name, "read_page");
        assert_ne!(served.revision, waiting.revision);
        let data = browser.data();
        assert_eq!(data["connection"], "connected");
        assert_eq!(data["extension_version"], "0.2.0");
        assert_eq!(
            data["browser"],
            json!({"id": "work", "label": "mini · Chrome · work"})
        );
        assert!(data.get("extension_outdated").is_none());
        assert_eq!(data["tabs"][0]["title"], "Home");
        // The status query belongs to the waiting catalog.
        let (_, answer) = browser
            .call(request(2, STATUS_TOOL), Instant::now())
            .unwrap();
        assert_eq!(answer.unwrap_err().code, INVALID_PARAMS);
        // A later hello replaces the catalog and keeps the session's state.
        browser.receive(1, &hello(&[("read_page", false), ("tabs", false)]), now);
        assert_eq!(catalog.descriptor().tools.len(), 5);
        assert_eq!(browser.data()["tabs"][0]["title"], "Home");

        assert!(browser.unlink(1, now).is_empty());
        assert_eq!(catalog.descriptor(), waiting);
        assert_eq!(browser.data()["connection"], "lost");
        assert!(browser.data().get("tabs").is_none());
    }

    #[test]
    fn the_tick_looks_for_browsers_every_second_on_the_sockets_it_has_no_connection_to() {
        let (mut browser, _) = browser();
        let now = Instant::now();
        assert!(browser.next_look() <= now);
        assert_eq!(browser.look(now), Vec::from_iter(socket::SLOTS));
        assert_eq!(browser.next_look(), now + LOOK_INTERVAL);
        let waiting = browser.data();
        assert_eq!(waiting["connection"], "waiting");
        // Finding none changes nothing the Agent sees.
        for slot in socket::SLOTS {
            browser.unreachable(slot, Unreachable::Absent, now);
        }
        assert_eq!(browser.data(), waiting);

        let _queued = opening(&mut browser, 1);
        browser.receive(1, &hello(&[("read_page", false)]), now);
        // It goes on looking, so it knows which others there are.
        assert_eq!(browser.look(now), [2, 3, 4, 5, 6, 7, 8]);

        // The browser closes and opens again, behind another socket: the session opens there.
        browser.unlink(1, now);
        assert_eq!(browser.data()["connection"], "lost");
        let mut queued = connect(&mut browser, 3, 2, "work", now);
        assert_eq!(sent(&mut queued), [open()]);
        browser.receive(2, &hello(&[("read_page", false)]), now);
        assert_eq!(browser.data()["connection"], "connected");
        // What the first connection's reader still hands over no longer counts.
        assert!(browser.unlink(1, now).is_empty());
        assert_eq!(browser.data()["connection"], "connected");
    }

    #[test]
    fn several_browsers_are_left_to_the_user_and_get_nothing_until_one_is_chosen() {
        let root = tempfile::tempdir().unwrap();
        let (mut browser, catalog) = browser();
        browser.last = LastBrowser::load(Some(root.path()));
        let now = Instant::now();
        let mut work = connect(&mut browser, 1, 1, "work", now);
        // The first one is not taken for the only one before the others had time to connect.
        assert_eq!(browser.next_deadline(), Some(now + SETTLE_TIME));
        browser.expire(now + SETTLE_TIME - Duration::from_millis(1));
        assert_eq!(browser.data()["connection"], "connecting");
        let mut home = connect(&mut browser, 2, 2, "home", now);
        browser.expire(now + SETTLE_TIME);
        let data = browser.data();
        assert_eq!(data["connection"], "choose");
        assert_eq!(
            data["browsers"],
            json!([
                {"id": "work", "label": "mini · Chrome · work", "in_use": false, "last_chosen": false},
                {"id": "home", "label": "mini · Chrome · home", "in_use": false, "last_chosen": false},
            ])
        );
        assert!(data["hint"].as_str().unwrap().contains("use_browser"));
        assert!(sent(&mut work).is_empty() && sent(&mut home).is_empty());

        // The user can look for the right one first.
        let mut show = request(1, SHOW_BROWSER_TOOL);
        show.args = json!({"browser": "home"});
        let (_, shown) = browser.call(show, now).unwrap();
        assert_eq!(
            shown.unwrap(),
            json!({"shown": {"id": "home", "label": "mini · Chrome · home"}})
        );
        assert_eq!(
            sent(&mut home),
            [json!({"type": "show_name", "label": "mini · Chrome · home"})]
        );
        let mut unnamed = request(2, SHOW_BROWSER_TOOL);
        unnamed.args = json!({});
        assert!(browser.call(unnamed, now).unwrap().1.is_err());

        // The choice is answered once the session is open.
        assert!(browser.call(choose(3, "home"), now).is_none());
        assert!(browser.has_calls());
        assert_eq!(sent(&mut home), [open()]);
        let answers = browser.receive(2, &hello(&[("read_page", false)]), now);
        assert_eq!(
            answers,
            [(
                json!(3),
                Ok(
                    json!({"browser": {"id": "home", "label": "mini · Chrome · home"}, "connection": "connected"})
                )
            )]
        );
        assert!(catalog.serves_extension());
        assert!(sent(&mut work).is_empty());
        // A Tick opened later takes it.
        assert_eq!(LastBrowser::load(Some(root.path())).id(), Some("home"));
        let (_, listed) = browser.call(request(4, BROWSERS_TOOL), now).unwrap();
        assert_eq!(
            listed.unwrap()["browsers"][1],
            json!({"id": "home", "label": "mini · Chrome · home", "in_use": true, "last_chosen": true})
        );
        // Nothing the other browser sends counts.
        browser.receive(1, &update(&[home_tab("Elsewhere")]), now);
        browser.receive(1, &hello(&[("other", false)]), now);
        assert_eq!(browser.data()["tabs"], json!([]));
        assert!(catalog.extension_tool("other").is_none());
    }

    #[test]
    fn the_browser_chosen_last_is_taken_at_once_when_it_connects() {
        let root = tempfile::tempdir().unwrap();
        let mut last = LastBrowser::load(Some(root.path()));
        last.choose("home").unwrap();
        let (mut browser, _) = browser();
        browser.last = last;
        let now = Instant::now();
        let mut work = connect(&mut browser, 1, 1, "work", now);
        let mut home = connect(&mut browser, 2, 2, "home", now);
        assert_eq!(sent(&mut home), [open()]);
        assert!(sent(&mut work).is_empty());
    }

    #[test]
    fn once_in_use_a_browser_that_goes_is_waited_for_and_no_other_is_used() {
        let (mut browser, catalog, mut queued) = connected();
        let now = Instant::now();
        let mut home = connect(&mut browser, 2, 2, "home", now);
        browser.call(request(10, "computer"), now);
        sent(&mut queued);
        let answers = browser.unlink(1, now);
        assert_eq!(
            answers[0].1.clone().unwrap_err().data,
            Some(json!({"code": "outcome_unknown"}))
        );
        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(data["browser"]["label"], "mini · Chrome · work");
        assert_eq!(data["browsers"][0]["id"], "home");
        assert!(data["hint"].as_str().unwrap().contains("went away"));
        assert!(!catalog.serves_extension());
        // However long it takes, and whatever else connects.
        browser.expire(now + Duration::from_secs(3600));
        let mut third = connect(&mut browser, 3, 3, "third", now);
        assert_eq!(browser.data()["connection"], "lost");
        assert!(sent(&mut home).is_empty() && sent(&mut third).is_empty());

        // The same browser comes back and gets its session again.
        let mut again = connect(&mut browser, 1, 4, "work", now);
        assert_eq!(sent(&mut again), [open()]);
        browser.receive(4, &hello(&[("read_page", false)]), now);
        assert_eq!(browser.data()["connection"], "connected");

        // Gone once more, only the user's word moves the Tick on.
        browser.unlink(4, now);
        assert!(browser.call(choose(11, "home"), now).is_none());
        assert_eq!(sent(&mut home), [open()]);
    }

    #[test]
    fn a_browser_that_goes_before_its_session_was_open_is_not_waited_for() {
        let (mut browser, _) = browser();
        let _queued = opening(&mut browser, 1);
        assert_eq!(browser.data()["connection"], "connecting");
        browser.unlink(1, Instant::now());
        assert_eq!(browser.data()["connection"], "waiting");
        // One the user chose is, also when its session never opened.
        let now = Instant::now();
        let _work = connect(&mut browser, 1, 2, "work", now);
        assert!(browser.call(choose(1, "work"), now).is_none());
        let answers = browser.unlink(2, now);
        assert_eq!(answers[0].0, json!(1));
        assert_eq!(
            answers[0].1.clone().unwrap_err().data,
            Some(json!({"code": "disconnected"}))
        );
        assert_eq!(browser.data()["connection"], "lost");
    }

    #[test]
    fn changing_the_browser_closes_the_session_in_the_one_before() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        let mut home = connect(&mut browser, 2, 2, "home", now);
        // Not while a call runs, whose outcome would be lost.
        browser.call(request(10, "computer"), now);
        let busy = browser.call(choose(11, "home"), now).unwrap().1;
        assert_eq!(busy.unwrap_err().data, Some(json!({"code": "busy"})));
        browser.receive(1, br#"{"type":"result","id":1,"ok":true}"#, now);

        let unknown = browser.call(choose(12, "nowhere"), now).unwrap().1;
        assert_eq!(
            unknown.unwrap_err().data,
            Some(json!({"code": "not_connected"}))
        );
        for args in [json!({}), json!({"browser": 7})] {
            let mut malformed = choose(13, "");
            malformed.args = args;
            let answer = browser.call(malformed, now).unwrap().1;
            assert_eq!(answer.unwrap_err().code, INVALID_PARAMS);
        }
        assert_eq!(browser.data()["connection"], "connected");

        sent(&mut queued);
        assert!(browser.call(choose(14, "home"), now).is_none());
        // Its connection is let go, which closes the session; the Tick connects to it again.
        assert!(!browser.holds(1));
        assert_eq!(
            queued.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        );
        assert!(browser.look(now).contains(&1));
        assert_eq!(sent(&mut home), [open()]);
        assert_eq!(browser.data()["connection"], "connecting");
        browser.receive(2, &hello(&[("read_page", false)]), now);

        // Choosing the one in use is answered at once and opens nothing.
        let (_, same) = browser.call(choose(15, "home"), now).unwrap();
        assert_eq!(same.unwrap()["browser"]["id"], "home");
        assert!(sent(&mut home).is_empty());
    }

    #[test]
    fn a_call_prepared_for_one_browser_is_stale_in_another_with_the_same_tools() {
        let (mut browser, catalog) = browser();
        let now = Instant::now();
        let tools = hello(&[("read_page", false), ("computer", true)]);
        let _work = connect(&mut browser, 1, 1, "work", now);
        let _home = connect(&mut browser, 2, 2, "home", now);
        browser.call(choose(1, "work"), now);
        browser.receive(1, &tools, now);
        let in_work = catalog.descriptor();
        // An approval open meanwhile, as the one of this very choice, keeps nobody from choosing.
        browser.chat(ChatNews {
            title: None,
            awaits_approval: true,
        });
        assert!(browser.call(choose(2, "home"), now).is_none());
        assert_ne!(catalog.descriptor().revision, in_work.revision);
        browser.receive(2, &tools, now);
        assert_eq!(catalog.descriptor().tools, in_work.tools);
        assert_ne!(catalog.descriptor().revision, in_work.revision);
    }

    #[test]
    fn a_choice_names_the_browser_as_the_user_knows_it() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        let mut home = connect(&mut browser, 2, 2, "home", now);
        sent(&mut queued);
        let mut misnamed = choose(1, "home");
        misnamed.args["label"] = json!("mini · Chrome · work");
        let error = browser.call(misnamed, now).unwrap().1.unwrap_err();
        assert_eq!(error.data, Some(json!({"code": "label_mismatch"})));
        assert!(
            error.message.contains("mini · Chrome · home"),
            "{}",
            error.message
        );
        for label in [Value::Null, json!(7)] {
            let mut malformed = choose(2, "home");
            malformed.args["label"] = label;
            let error = browser.call(malformed, now).unwrap().1.unwrap_err();
            assert_eq!(error.code, INVALID_PARAMS);
        }
        // Nothing was done: the session stays where it is.
        assert!(browser.is_connected() && browser.holds(1));
        assert!(sent(&mut home).is_empty());
    }

    #[test]
    fn a_choice_whose_session_does_not_open_is_answered_with_the_reason() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        let _queued = connect(&mut browser, 1, 1, "work", now);
        assert!(browser.call(choose(1, "work"), now).is_none());
        assert!(
            browser
                .expire(now + OPEN_TIMEOUT - Duration::from_millis(1))
                .is_empty()
        );
        let answers = browser.expire(now + OPEN_TIMEOUT);
        assert_eq!(
            answers[0].1.clone().unwrap_err().data,
            Some(json!({"code": "timed_out"}))
        );
        assert!(!browser.has_calls());

        assert!(browser.call(choose(2, "work"), now).is_none());
        let answers = browser.receive(
            1,
            br#"{"type":"refused","protocol":2,"code":"session","message":"already connected"}"#,
            now,
        );
        let error = answers[0].1.clone().unwrap_err();
        assert!(
            error.message.contains("already connected"),
            "{}",
            error.message
        );
        assert_eq!(browser.data()["connection"], "refused");
    }

    #[test]
    fn browsers_with_the_same_name_are_told_apart_by_the_end_of_their_ids() {
        let (mut browser, _) = browser();
        let now = Instant::now();
        let alike = |id: &str| {
            serde_json::to_vec(
                &json!({"type": "browser", "id": id, "product": "Chrome", "extension_version": "0.2.0"}),
            )
            .unwrap()
        };
        let mut connections = Vec::new();
        for (slot, id) in [(1, "aaaa-1111"), (2, "bbbb-2222")] {
            let (outbound, queued) = mpsc::unbounded_channel();
            browser.link(slot, slot as u64, outbound);
            browser.receive(slot as u64, &alike(id), now);
            connections.push(queued);
        }
        let labels = |browser: &Browser| -> Vec<String> {
            browser
                .browsers()
                .into_iter()
                .map(|one| one.label)
                .collect()
        };
        assert_eq!(labels(&browser), ["Chrome · 1111", "Chrome · 2222"]);
        // The user gives one a name.
        browser.receive(2, &who("home"), now);
        assert_eq!(labels(&browser), ["Chrome", "mini · Chrome · home"]);
    }

    #[test]
    fn a_host_the_tick_does_not_know_is_told_as_such_and_never_as_a_missing_extension() {
        let (mut browser, _) = browser();
        let now = Instant::now();
        browser.unreachable(1, Unreachable::Refused("reload the extension".into()), now);
        let data = browser.data();
        assert_eq!(data["connection"], "refused");
        assert_eq!(data["error"], "reload the extension");
        assert!(data.get("hint").is_none());
        // It is looked at again with the others, so the browser is used soon after its restart.
        assert!(browser.look(now).contains(&1));

        // Another browser is used all the same, and the refusal goes with the host.
        let mut queued = connect(&mut browser, 2, 1, "work", now);
        browser.expire(now + SETTLE_TIME);
        assert_eq!(sent(&mut queued), [open()]);
        browser.unlink(1, now);
        assert_eq!(browser.data()["connection"], "refused");
        browser.unreachable(1, Unreachable::Absent, now);
        assert_eq!(browser.data()["connection"], "waiting");
    }

    #[test]
    fn an_outdated_extension_is_told_in_the_state_and_its_tools_go_on_working() {
        let (mut browser, _, _queued) = connected();
        let now = Instant::now();
        let old = json!({
            "type": "hello", "extension_version": "0.1.0",
            "catalog": [{"name": "tabs", "description": "List.", "input_schema": {"type": "object"}, "mutates": false}],
        });
        browser.receive(1, &serde_json::to_vec(&old).unwrap(), now);
        let data = browser.data();
        assert_eq!(data["connection"], "connected");
        let note = data["extension_outdated"].as_str().unwrap();
        for part in ["0.1.0", EXTENSION_VERSION, "chrome://extensions"] {
            assert!(note.contains(part), "{note}");
        }
        assert!(browser.call(request(1, "tabs"), now).is_none());
    }

    #[test]
    fn a_call_that_waits_for_approval_is_told_to_the_page_until_none_does() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        let waits = |awaits_approval| ChatNews {
            title: None,
            awaits_approval,
        };
        browser.call(request(1, "read_page"), now);
        sent(&mut queued);
        browser.chat(waits(true));
        browser.chat(waits(true));
        let told = json!({"type": "waiting", "where": "Tickloop Code"});
        assert_eq!(sent(&mut queued), std::slice::from_ref(&told));
        // The user's turn is no work of the Agent's.
        assert_eq!(browser.mark(4, now), None);

        // A browser that comes back is told again once the session is open.
        browser.unlink(1, now);
        let mut queued = connect(&mut browser, 1, 2, "work", now);
        assert_eq!(sent(&mut queued), [open()]);
        browser.receive(2, &hello(&[("read_page", false)]), now);
        assert_eq!(sent(&mut queued), [told]);
        // Not by every hello.
        browser.receive(2, &hello(&[("read_page", false)]), now);
        assert!(sent(&mut queued).is_empty());
        browser.chat(waits(false));
        assert_eq!(sent(&mut queued), [json!({"type": "waiting"})]);
    }

    #[test]
    fn calls_are_relayed_and_answered_with_the_extensions_result() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        let before = unix_ms(SystemTime::now());
        assert!(browser.call(request(10, "read_page"), now).is_none());
        assert!(browser.call(request(11, "computer"), now).is_none());
        let after = unix_ms(SystemTime::now());
        let mut calls = sent(&mut queued);
        // Each call says when the Tick gives up on it, on the wall clock: 55 seconds from now.
        for call in &mut calls {
            let deadline = call["deadline_ms"].as_u64().unwrap();
            assert!((before + 55_000..=after + 55_000).contains(&deadline));
            call.as_object_mut().unwrap().remove("deadline_ms");
        }
        assert_eq!(
            calls,
            [
                json!({"type": "call", "id": 1, "tool": "read_page", "args": {"tab_id": 4}, "timeout_ms": 55000}),
                json!({"type": "call", "id": 2, "tool": "computer", "args": {"tab_id": 4}, "timeout_ms": 55000}),
            ]
        );

        let answers = browser.receive(
            1,
            br#"{"type":"result","id":2,"ok":false,"error":{"message":"The user denied this.","code":"denied"}}"#,
            now,
        );
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(answers[0].0, json!(11));
        assert_eq!(error.code, TOOL_FAILED);
        assert_eq!(error.message, "The user denied this.");
        assert_eq!(error.data, Some(json!({"code": "denied"})));

        let answers = browser.receive(
            1,
            br#"{"type":"result","id":1,"ok":true,"result":"- main"}"#,
            now,
        );
        assert_eq!(answers, [(json!(10), Ok(json!("- main")))]);
        assert!(browser.data().get("last_step").is_none());
        // An answer to no call in flight, or a second one, changes nothing.
        assert!(
            browser
                .receive(1, br#"{"type":"result","id":1,"ok":true}"#, now)
                .is_empty()
        );
        assert!(!browser.has_calls());
        assert!(
            browser
                .call(request(12, "unknown"), now)
                .unwrap()
                .1
                .is_err()
        );
        // A call too large to send once the host adds the session fails here.
        let mut large = request(13, "read_page");
        large.args = json!({"text": "x".repeat(frame::TO_EXTENSION_MAX_BYTES - 100)});
        assert_eq!(
            browser.call(large, now).unwrap().1.unwrap_err().code,
            INVALID_PARAMS
        );
        assert!(sent(&mut queued).is_empty());
    }

    #[test]
    fn a_call_the_extension_does_not_answer_in_time_fails_and_a_change_is_unknown() {
        let (mut browser, _, _queued) = connected();
        let now = Instant::now();
        browser.call(request(10, "read_page"), now);
        browser.call(request(11, "computer"), now + Duration::from_secs(1));
        assert_eq!(browser.next_deadline(), Some(now + CALL_TIMEOUT));
        assert!(
            browser
                .expire(now + CALL_TIMEOUT - Duration::from_millis(1))
                .is_empty()
        );

        let answers = browser.expire(now + CALL_TIMEOUT);
        assert_eq!(answers.len(), 1);
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(error.code, TOOL_FAILED);
        assert_eq!(error.data, Some(json!({"code": "timed_out"})));
        assert!(
            error.message.contains("did not answer within 55 seconds"),
            "{}",
            error.message
        );

        let answers = browser.expire(now + CALL_TIMEOUT + Duration::from_secs(1));
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(answers[0].0, json!(11));
        assert_eq!(error.data, Some(json!({"code": "outcome_unknown"})));
        assert!(
            error.message.contains("whether it took effect is unknown"),
            "{}",
            error.message
        );
        assert_eq!(browser.next_deadline(), None);
        // The late result is dropped.
        assert!(
            browser
                .receive(1, br#"{"type":"result","id":2,"ok":true}"#, now)
                .is_empty()
        );
    }

    #[test]
    fn calls_in_flight_fail_when_the_host_goes_away_and_nothing_is_resent() {
        let (mut browser, catalog, mut queued) = connected();
        browser.call(request(10, "read_page"), Instant::now());
        browser.call(request(11, "computer"), Instant::now());
        sent(&mut queued);
        let mut answers = browser.unlink(1, Instant::now());
        answers.sort_by_key(|(id, _)| id.as_u64());
        let codes: Vec<_> = answers
            .iter()
            .map(|(_, answer)| answer.clone().unwrap_err().data.unwrap()["code"].clone())
            .collect();
        assert_eq!(codes, [json!("disconnected"), json!("outcome_unknown")]);
        assert!(sent(&mut queued).is_empty());
        assert_eq!(catalog.descriptor().tools[0].name, STATUS_TOOL);
        // The stale connection's messages no longer count.
        assert!(
            browser
                .receive(1, br#"{"type":"result","id":1,"ok":true}"#, Instant::now())
                .is_empty()
        );
    }

    #[test]
    fn a_refusal_is_shown_and_tried_again_later() {
        let (mut browser, catalog, mut queued) = connected();
        browser.call(request(10, "computer"), Instant::now());
        sent(&mut queued);
        let now = Instant::now();
        // A host of another version refuses the session.
        let answers = browser.receive(
            1,
            br#"{"type":"refused","protocol":3,"code":"protocol","message":"the Tick speaks relay protocol 2 and this host speaks 3; update the one that is older"}"#,
            now,
        );
        assert_eq!(
            answers[0].1.clone().unwrap_err().data,
            Some(json!({"code": "outcome_unknown"}))
        );
        let refused = browser.data();
        assert_eq!(refused["connection"], "refused");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("this host speaks 3")
        );
        assert_eq!(catalog.descriptor().tools[0].name, STATUS_TOOL);
        // The Tick lets the connection go, and tries again only after a while.
        assert!(!browser.holds(1));
        assert!(queued.try_recv().is_err());
        assert!(!browser.look(now).contains(&1));
        assert!(browser.look(now + REFUSED_RETRY).contains(&1));
        assert_eq!(browser.status()["error"], refused["error"]);

        // Trying again opens the session.
        let mut queued = connect(&mut browser, 1, 2, "work", now);
        assert_eq!(sent(&mut queued), [open()]);
        browser.receive(2, &hello(&[("read_page", false)]), now);
        assert_eq!(browser.data()["connection"], "connected");

        // A catalog this Tick cannot serve is refused here, and a gone host ends the refusal.
        browser.receive(2, &hello(&[("tabs", false), ("tabs", true)]), now);
        assert!(
            browser.data()["error"]
                .as_str()
                .unwrap()
                .contains("duplicate"),
            "{}",
            browser.data()
        );
        browser.unreachable(1, Unreachable::Absent, now);
        assert_eq!(browser.data()["connection"], "lost");
    }

    #[test]
    fn the_chats_title_goes_to_the_host_with_every_open_and_at_once_when_it_changes() {
        let (mut browser, _) = browser();
        let titled = |title: &str| ChatNews {
            title: Some(title.into()),
            awaits_approval: false,
        };
        let open_titled = |title: &str| {
            let mut open = open();
            open["chat_title"] = json!(title);
            open
        };
        // Told before any host serves, it waits for the next open.
        browser.chat(titled("  Fix the login page\n"));
        let mut queued = opening(&mut browser, 1);
        assert_eq!(sent(&mut queued), [open_titled("Fix the login page")]);

        // A new one goes at once; the same one again, a blank one or none sends nothing.
        browser.chat(titled("Fix the login redirect"));
        browser.chat(titled("Fix the login redirect"));
        browser.chat(titled(" "));
        browser.chat(ChatNews {
            title: None,
            awaits_approval: false,
        });
        assert_eq!(
            sent(&mut queued),
            [json!({"type": "chat_title", "chat_title": "Fix the login redirect"})]
        );

        // The next connection opens with the latest.
        browser.unlink(1, Instant::now());
        let mut queued = opening(&mut browser, 2);
        assert_eq!(sent(&mut queued), [open_titled("Fix the login redirect")]);
    }

    #[test]
    fn a_tick_chat_request_is_taken_before_the_stream_and_any_other_line_is_left_to_it() {
        let line = |text: &str| InboundFrame::Line(text.to_owned());
        let asked = |params: &str| {
            chat_request(&line(&format!(
                r#"{{"jsonrpc":"2.0","id":"c","method":"tick/chat","params":{params}}}"#
            )))
            .unwrap()
        };
        for (params, title, awaits_approval) in [
            (r#"{"title":"Plan the trip"}"#, Some("Plan the trip"), false),
            (
                r#"{"title":"Plan the trip","waiting":{"calls":2}}"#,
                Some("Plan the trip"),
                true,
            ),
            // A Chat without a title is told too.
            (r#"{"waiting":{"calls":1}}"#, None, true),
            (r#"{"title":null,"waiting":null}"#, None, false),
            (r#"{"waiting":{"calls":0}}"#, None, false),
            ("{}", None, false),
        ] {
            let (id, chat) = asked(params);
            assert_eq!(id, json!("c"));
            assert_eq!(
                chat.unwrap(),
                ChatNews {
                    title: title.map(str::to_owned),
                    awaits_approval
                },
                "{params}"
            );
        }
        for malformed in [r#"{"title":7}"#, r#"{"waiting":true}"#, r#"{"waiting":{}}"#] {
            let (_, chat) = asked(malformed);
            assert_eq!(chat.unwrap_err().code, INVALID_PARAMS, "{malformed}");
        }
        for other in [
            r#"{"jsonrpc":"2.0","id":1,"method":"tick/read","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tick/call","params":{"tool":"tick/chat"}}"#,
            r#"{"jsonrpc":"2.0","method":"tick/chat","params":{"title":"no id"}}"#,
            r#"{"jsonrpc":"1.0","id":3,"method":"tick/chat","params":{"title":"t"}}"#,
            "tick/chat",
        ] {
            assert!(chat_request(&line(other)).is_none(), "{other}");
        }
        assert!(chat_request(&InboundFrame::TooLarge(b"tick/chat".to_vec())).is_none());
    }

    #[test]
    fn the_state_carries_the_name_and_color_the_browser_shows_the_session_by() {
        let (mut browser, _, _queued) = connected();
        assert!(browser.data().get("label").is_none());
        browser.receive(
            1,
            br#"{"type":"update","state":{"tabs":[],"label":"ticks \u00b7 9897","group_color":"cyan"}}"#,
            Instant::now(),
        );
        let data = browser.data();
        assert_eq!(data["label"], "ticks · 9897");
        assert_eq!(data["group_color"], "cyan");
    }

    #[test]
    fn updates_replace_the_session_state_and_stop_reaches_the_host() {
        let (mut browser, _, mut queued) = connected();
        browser.receive(
            1,
            br#"{"type":"update","state":{"tabs":[{"id":5,"title":"Cart","url":"https://shop.example/cart","active":true}],"pending":[{"id":"s1","kind":"user_step","summary":"Pay the order","domain":"shop.example","tab_id":5}],"last_event":"The user opened the cart"}}"#,
            Instant::now(),
        );
        let data = browser.data();
        assert_eq!(data["tabs"][0]["id"], 5);
        assert_eq!(data["pending"][0]["kind"], "user_step");
        assert_eq!(data["pending"][0]["tab_id"], 5);
        assert_eq!(data["last_event"], "The user opened the cart");
        assert!(browser.stop());
        assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
        browser.unlink(1, Instant::now());
        assert!(!browser.stop());
    }

    #[test]
    fn a_tab_the_user_asks_to_see_is_told_to_be_gone_when_the_answer_no_longer_has_it() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        browser.show_tab(4, now);
        assert_eq!(
            sent(&mut queued),
            [json!({"type": "show_tab", "tab_id": 4})]
        );
        browser.receive(1, &update(&[home()]), now);
        assert_eq!(browser.notice(now), None);

        // The tab was closed in the meantime.
        browser.show_tab(4, now);
        browser.receive(1, &update(&[]), now);
        assert_eq!(browser.notice(now), Some(Notice::TabGone));
        assert_eq!(browser.next_redraw(now), Some(now + NOTICE_TIME));
        assert_eq!(browser.notice(now + NOTICE_TIME), None);
        assert_eq!(browser.data()["tabs"], json!([]));

        // One that goes long after the browser showed it went for another reason.
        browser.receive(1, &update(&[home()]), now);
        browser.show_tab(4, now);
        browser.receive(1, &update(&[home()]), now);
        let later = now + SHOW_TAB_ANSWER;
        assert_eq!(browser.next_deadline(), Some(later));
        browser.expire(later);
        browser.receive(1, &update(&[]), later);
        assert_eq!(browser.notice(later), None);

        // An extension that cannot show a tab does not answer.
        browser.receive(1, &update(&[home()]), now);
        browser.show_tab(4, now);
        browser.expire(later);
        assert_eq!(browser.notice(later), Some(Notice::TabNotShown));

        // Nothing is sent without a browser.
        browser.unlink(1, now);
        sent(&mut queued);
        browser.show_tab(4, now);
        assert!(sent(&mut queued).is_empty());
    }

    #[test]
    fn a_running_call_marks_its_tab_or_the_current_one_and_a_stop_ends_the_marks() {
        let (mut browser, _, _queued) = connected();
        let now = Instant::now();
        let mut elsewhere = request(10, "read_page");
        elsewhere.args = json!({"tab_id": 9});
        browser.call(elsewhere, now);
        assert_eq!(browser.mark(9, now), Some(Mark::Strong));
        assert_eq!(browser.mark(4, now), None);
        let mut current = request(11, "computer");
        current.args = json!({});
        browser.call(current, now);
        assert_eq!(browser.mark(4, now), Some(Mark::Strong));

        // A call answered long ago marks nothing; one still running does.
        browser.receive(1, br#"{"type":"result","id":1,"ok":true}"#, now);
        let later = now + Duration::from_secs(30);
        assert_eq!(browser.mark(9, later), None);
        assert_eq!(browser.mark(4, later), Some(Mark::Soft));
        assert!(browser.stop());
        assert_eq!(browser.mark(4, later), None);
        assert_eq!(browser.next_redraw(later), None);
    }

    #[test]
    fn what_is_not_a_message_is_ignored_and_a_malformed_one_is_refused_even_when_connected() {
        let (mut browser, catalog) = browser();
        let mut queued = opening(&mut browser, 1);
        sent(&mut queued);
        let now = Instant::now();
        // A first frame that is JSON but no object with a type.
        for ignored in [&b"[1,2]"[..], br#""x""#] {
            assert!(browser.receive(1, ignored, now).is_empty());
        }
        assert_eq!(browser.data()["connection"], "connecting");

        browser.receive(1, &hello(&[("read_page", false), ("computer", true)]), now);
        assert!(browser.call(request(10, "computer"), now).is_none());
        // A hello whose catalog is not an array, while connected.
        let answers = browser.receive(
            1,
            br#"{"type":"hello","extension_version":"0.2.0","catalog":{}}"#,
            now,
        );
        let data = browser.data();
        assert_eq!(data["connection"], "refused");
        assert!(
            data["error"]
                .as_str()
                .unwrap()
                .starts_with("the native host sent a malformed \"hello\""),
            "{data}"
        );
        assert_eq!(catalog.descriptor().tools[0].name, STATUS_TOOL);
        // The change in flight has an unknown outcome, as when the host goes away.
        assert_eq!(answers.len(), 1);
        assert_eq!(
            answers[0].1.clone().unwrap_err().data,
            Some(json!({"code": "outcome_unknown"}))
        );
    }

    /// Whether `data` fits a `tick/update`, with room for the update's own fields.
    fn fits_an_update(data: &Value) -> bool {
        serde_json::to_vec(data).unwrap().len() + 1024 < tick_protocol::MAX_UPDATE_BYTES
    }

    #[test]
    fn what_the_host_passes_on_cannot_grow_the_state_past_an_update() {
        let kib = |count: usize| "x".repeat(count * 1024);
        let now = Instant::now();
        // A refusal whose message is 600 KiB long.
        let (mut browser, catalog) = browser();
        let _queued = opening(&mut browser, 1);
        let refused =
            json!({"type": "refused", "protocol": 2, "code": "malformed", "message": kib(600)});
        browser.receive(1, &serde_json::to_vec(&refused).unwrap(), now);
        assert_eq!(browser.data()["connection"], "refused");
        assert!(fits_an_update(&browser.data()));
        assert!(fits_an_update(&browser.status()));
        assert!(
            browser.data()["error"].as_str().unwrap().chars().count() <= relay::MAX_MESSAGE_CHARS
        );
        assert_eq!(catalog.descriptor().tools[0].name, STATUS_TOOL);

        // A catalog with two tools of the same name over 300 KiB long.
        let _queued = opening(&mut browser, 2);
        let name = kib(300);
        browser.receive(2, &hello(&[(&name, false), (&name, true)]), now);
        assert_eq!(browser.data()["connection"], "refused");
        assert!(fits_an_update(&browser.data()));

        // A tool whose name is 400 KiB long, accepted and called, beside 40 tabs at their limits.
        let _queued = opening(&mut browser, 3);
        let name = kib(400);
        browser.receive(3, &hello(&[(&name, true)]), now);
        let tabs: Vec<_> = (0..40)
            .map(|id| json!({"id": id, "title": "\u{1}".repeat(500), "url": "\"".repeat(5000), "active": id == 0}))
            .collect();
        browser.receive(3, &update(&tabs), now);
        assert_eq!(
            browser.data()["connection"],
            "connected",
            "{}",
            browser.data()["error"]
        );
        assert!(browser.call(request(1, &name), now).is_none());
        let data = browser.data();
        assert_eq!(data["tabs"].as_array().unwrap().len(), 32);
        assert!(fits_an_update(&data));
    }

    #[test]
    fn a_looked_at_card_answers_keys_and_hands_on_the_ones_it_has_no_use_for() {
        use crossterm::event::KeyEvent;

        let (mut browser, _, mut queued) = connected();
        let mut view = View {
            help: false,
            focused: false,
            stopped: false,
            told_rows: None,
            tab_rows: vec![(1, 4), (2, 7)],
        };
        let now = Instant::now();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Char('s')), now),
            None
        );
        assert!(view.stopped);
        assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
        // A digit shows the tab listed at that place, and one past the list does nothing.
        for digit in ['2', '3'] {
            assert_eq!(
                press(&mut view, &mut browser, &key(KeyCode::Char(digit)), now),
                None
            );
        }
        assert_eq!(
            sent(&mut queued),
            [json!({"type": "show_tab", "tab_id": 7})]
        );
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Char('?')), now),
            None
        );
        assert!(view.help);
        // Stop is not a key of the help overlay, which Backspace closes; Esc is handed on.
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Char('s')), now),
            None
        );
        assert!(sent(&mut queued).is_empty());
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Esc), now),
            Some("esc")
        );
        assert!(view.help);
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Backspace), now),
            None
        );
        assert!(!view.help);
        for (code, name) in [
            (KeyCode::Esc, "esc"),
            (KeyCode::Up, "up"),
            (KeyCode::Down, "down"),
            (KeyCode::Left, "left"),
            (KeyCode::Right, "right"),
            (KeyCode::Tab, "tab"),
            (KeyCode::BackTab, "backtab"),
        ] {
            assert_eq!(press(&mut view, &mut browser, &key(code), now), Some(name));
        }
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Char('x')), now),
            None
        );
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Backspace), now),
            None
        );
        let control_up = KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
        assert_eq!(press(&mut view, &mut browser, &control_up, now), None);
    }

    #[test]
    fn a_wait_for_the_first_browser_that_runs_long_is_said_once() {
        let (mut browser, _) = browser();
        let started = Instant::now();
        let due = browser.next_deadline().expect("the wait has a deadline");
        assert!(due >= started + LONG_WAIT - Duration::from_secs(1) && due <= started + LONG_WAIT);
        assert!(browser.expire(due - Duration::from_millis(1)).is_empty());
        assert!(browser.data().get("long_wait").is_none());
        let first = hint(browser.setup());
        assert_eq!(browser.data()["hint"], first);

        // A minute without an extension changes the state, so a subscribed Agent hears it.
        assert!(browser.expire(due).is_empty());
        let data = browser.data();
        assert_eq!(data["connection"], "waiting");
        assert_eq!(data["long_wait"], true);
        let long = data["hint"].as_str().unwrap();
        assert!(
            long.starts_with("No extension has connected for over a minute: Chrome, Chromium or Edge may not be open, the Tickloop extension may not be installed or enabled in it")
                && long.contains("opening the extension's side panel tries at once. ")
                && long.ends_with(&first),
            "{long}"
        );
        assert_eq!(browser.next_deadline(), None);

        // A browser whose session never opens leaves the wait as long as it was.
        let _queued = opening(&mut browser, 1);
        assert_eq!(browser.unlink(1, Instant::now()), Vec::new());
        assert_eq!(browser.data()["long_wait"], true);

        // One that serves ends it.
        let _queued = opening(&mut browser, 2);
        browser.receive(2, &hello(&[("read_page", false)]), Instant::now());
        assert_eq!(browser.data()["connection"], "connected");
        assert!(browser.data().get("long_wait").is_none());
        assert_eq!(browser.next_deadline(), None);
    }

    #[test]
    fn the_hint_says_how_the_registration_went() {
        let mut setup = Setup {
            session: Session::new(Some(SESSION), None, 1),
            socket_directory: PathBuf::from("/tmp/s"),
            registration: Ok(Vec::new()),
        };
        assert!(hint(&setup).starts_with("No Chrome"));
        setup.registration = Ok(vec![registration::Entry {
            browser: "Google Chrome",
            manifest: PathBuf::from("/m.json"),
            status: registration::Status::Failed {
                error: "read-only".into(),
            },
        }]);
        assert!(hint(&setup).contains("Google Chrome failed: read-only"));
        setup.registration = Err("no home".into());
        assert!(hint(&setup).contains("no home"));

        // What opening the Tick wrote is said first.
        setup.registration = Ok(vec![
            registration::Entry {
                browser: "Google Chrome",
                manifest: PathBuf::from("/c/ai.tickloop.browser.json"),
                status: registration::Status::Written,
            },
            registration::Entry {
                browser: "Microsoft Edge",
                manifest: PathBuf::from("/e/ai.tickloop.browser.json"),
                status: registration::Status::Replaced {
                    previous_path: Some("/other/tick-browser".into()),
                },
            },
        ]);
        let hint = hint(&setup);
        assert!(
            hint.starts_with(
                "Registered the native messaging host for Google Chrome at /c/ai.tickloop.browser.json. Pointed Microsoft Edge's native messaging host at /e/ai.tickloop.browser.json to this program; it named /other/tick-browser before. Open Chrome"
            ) && hint.ends_with("it connects to this Tick by itself, usually within seconds. If the extension is not installed, load it in chrome://extensions (turn on Developer mode, choose Load unpacked and pick the extension's folder)."),
            "{hint}"
        );
    }
}
