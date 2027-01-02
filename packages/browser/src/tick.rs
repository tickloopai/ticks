//! The Browser Tick its host launches, one for each session: it connects to the native host of every
//! browser there is, opens its session in the one the user chose or the only one, offers that
//! extension's tools and relays their calls, and shows the session's tabs in its card. While no
//! native host serves, it waits and tries again; once it uses a browser it takes no other by itself.
//! A browser on another computer of the user is reached through Tickloop's Daemon, which stands in
//! for its native host.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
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
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use tick_market::{
    config::Settings,
    runtime,
    terminal::{CLICKS_ON, TerminalSession, VisibleTerminalSession},
    viewport::{CardRows, KeyBubbling},
};
use tick_protocol::{FileArguments, INVALID_PARAMS, TOOL_FAILED};
use tick_provider::error::{Error, Result};
use tick_relay::frame;
use tick_sdk::stream::{InboundFrame, RpcError, TickStream, ToolRequest};
use tokio::{
    io::AsyncWriteExt,
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::mpsc,
    time::Instant,
};

use crate::{
    DEVELOPMENT_INSTALL, EXTENSION_IDS, EXTENSION_STORE_URL, EXTENSION_VERSION, HOST_NAME,
    catalog::{BROWSERS_TOOL, Catalog, SHOW_BROWSER_TOOL, STATUS_TOOL, USE_BROWSER_TOOL},
    is_outdated,
    last_browser::LastBrowser,
    registration,
    relay::{
        self, Account, BrowserInfo, BrowserState, CallResult, FromHost, HostHello, Identity,
        ToHost, code,
    },
    remote::{self, Absence, LIST_TIME, RemoteBrowsers},
    socket::{self, Unreachable},
    view::{self, View},
    work::{Mark, TabWork},
};

/// How long a relayed call waits for the extension: inside the host's 60 seconds for a `tick/call`,
/// so the Agent learns what happened from the Tick rather than from the host giving up.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(55);
/// How long a call stopped because its files were too slow has to be answered, still inside the
/// host's time: only the answer says whether it ran.
const STOP_TIME: Duration = Duration::from_secs(3);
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
/// How long a browser of this computer has to connect after this run wrote its manifest, before one
/// on another computer is taken or offered: the extension tries at most 30 seconds apart, and the
/// browser then starts the host.
pub const LOCAL_JOIN_TIME: Duration = Duration::from_secs(32);
/// How long `use_browser` waits for the session to open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a browser that went away is likely to come back by itself, as when its connection was
/// lost for a moment.
const LOST_WAIT: Duration = Duration::from_secs(15);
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

/// What the state says while browsers on other computers are held back for `LOCAL_JOIN_TIME`.
const JUST_REGISTERED_NOTE: &str = "The native messaging host was registered only now, and the extension of a browser that is open here can take half a minute to find it. Wait for that first: ask the user nothing and do not offer the install page yet. If none connects, the browsers on other computers come next.";
/// What `browsers` says meanwhile of those on other computers.
const LOCAL_FIRST_NOTE: &str = "There are browsers on other computers, and one on this computer is likely to connect within half a minute. Wait for it, unless the user wants a browser on another computer: then call browsers with other_computers true.";

/// What the state says while the user has to choose a browser.
const CHOOSE_HINT: &str = "Ask the user to confirm which browser to use by label, then call use_browser with its id and label. When the user cannot tell them apart, show_browser has one show its label in its own window.";
/// What the state says once the browser in use went away.
const LOST_HINT: &str = "The browser this Chat uses went away. It may be back in a moment, and the Tick then goes on in it by itself: do meanwhile what needs no browser. Once it is back, read the page before you repeat anything.";
/// What the state says once it did not come back within `LOST_WAIT`.
const LONG_LOST_HINT: &str = "The browser this Chat uses went away and did not come back. Tell the user, and stop working in the browser; the Tick goes on in it by itself once it is open again. Use another browser only when the user says so, with use_browser.";

/// What the state says once a browser went away that the Tick could not tell from another one.
const CHOOSE_AGAIN_HINT: &str = "The browser this Chat uses went away. When one like it connects, the Tick cannot be certain that it is the same, so it goes on in none by itself. Tell the user that `browser` was lost and which `browsers` are connected, ask them to choose again, and then call use_browser with its id and label, also when the label is the same.";

/// What the state says once a browser went away that is there the other way: on a socket of this
/// computer instead of through the Daemon, or the reverse.
const OTHER_WAY_HINT: &str = "The browser this Chat uses went away, and the same browser is connected another way now, as `browsers` shows. The Tick does not change over by itself, as the tabs of this Chat and a stop by the user stay behind. Tell the user, and call use_browser with its id and label once they want to go on there. If the connection of before is back first, the Tick goes on by itself.";

/// The optional request in which Tickloop tells a Tick the title of the Chat that opened it and
/// whether calls to it wait for the user's approval, after initialization and whenever they change
/// (Tick protocol, Section 9). A host that does not send it leaves the session named by its
/// directory.
const CHAT_METHOD: &str = "tick/chat";

const STOPPED: &str = "stopped";
/// The code of a call that may have run although its answer never came.
const OUTCOME_UNKNOWN: &str = "outcome_unknown";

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
    /// The user has to confirm a browser.
    Choose,
    /// The session is open, in an extension of this version.
    Connected { version: String },
    /// The browser in use went away.
    Lost,
    /// A host or the Tick refused the other side, for `message`.
    Refused { message: String },
}

impl Connection {
    const CONNECTED: &'static str = "connected";

    fn name(&self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Connecting => "connecting",
            Self::Choose => "choose",
            Self::Connected { .. } => Self::CONNECTED,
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
    /// The browser was asked to stop.
    StopSent,
}

/// How the session goes on after the browser in use went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comeback {
    /// By itself, once the same browser is there again the same way.
    ByItself,
    /// The same browser is there the other way, which the user has to choose.
    OtherWay,
    /// The user has to choose, as the Tick could take another browser for this one.
    Uncertain,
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
    deadline: Instant,
    /// The files on their way with it, when the browser is on another computer.
    carried: Carried,
    stop: Option<Stop>,
}

#[derive(PartialEq, Eq)]
enum Stop {
    User,
    Timeout,
}

/// How the Tick reaches a browser.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Way {
    /// The local socket with this number, which the browser's own host serves.
    Local(usize),
    /// Tickloop's Daemon, for the browser with this id in its list, one on another computer.
    Remote(String),
}

impl Way {
    fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

/// What to connect to at the Daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The list of the browsers on other computers.
    List,
    /// The browser with this id in the list.
    Browser(String),
}

/// A connection to the host of one browser.
struct Link {
    generation: u64,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    /// Who the browser is, once its host said so.
    browser: Option<BrowserInfo>,
    handshake_deadline: Option<Instant>,
}

/// The browser the Tick uses.
struct InUse {
    identity: Identity,
    /// What it is called, as it was when it was last connected.
    label: String,
    /// The user chose it, or the session was open in it: from then on the Tick uses no other one
    /// by itself.
    is_kept: bool,
    way: Way,
    stage: Stage,
}

/// Where the session stands in the browser in use.
enum Stage {
    /// It went away at `since`, and `is_long` once `LOST_WAIT` passed.
    Gone {
        since: Instant,
        is_long: bool,
    },
    Identifying,
    Opening,
    Open {
        version: String,
    },
    Refused {
        message: String,
    },
}

/// A `use_browser` call, answered once the session is open in the browser it chose.
struct Choosing {
    request: Value,
    deadline: Instant,
    /// Why the choice could not be written down.
    unwritten: Option<String>,
}

impl Choosing {
    fn failed(self, reason: String, code: &str) -> Answer {
        let saved = match self.unwritten {
            Some(error) => {
                format!("The choice applies to this Tick only. Saving it failed: {error}.")
            }
            None => "The choice was saved.".to_owned(),
        };
        let message = format!(
            "{reason}. {saved} Check connection and browser in the Tick state before choosing again."
        );
        (
            self.request,
            Err(RpcError::new(TOOL_FAILED, message).with_data(json!({"code": code}))),
        )
    }
}

/// A `show_browser` call for a browser on another computer the Tick has no connection to yet,
/// answered once its name was sent there or that failed.
struct Naming {
    request: Value,
    browser: Listed,
}

/// A `browsers` call, answered once the browsers on other computers are known or at `deadline`.
struct Listing {
    request: Value,
    /// It asks for those on other computers.
    asks_remote: bool,
    deadline: Instant,
}

/// A browser that is connected now.
struct Reachable<'a> {
    way: Way,
    identity: Identity,
    label: String,
    extension_version: &'a str,
}

/// A browser as the Agent and the card tell it from the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub id: String,
    pub label: String,
    pub in_use: bool,
    pub last_chosen: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub other_computer: bool,
    #[serde(skip)]
    identity: Identity,
    #[serde(skip)]
    way: Way,
    #[serde(skip)]
    is_outdated: bool,
}

/// What the Tick knows of the browsers and the calls it relays. The loop hands it what arrives and
/// sends the answers it returns.
pub struct Browser {
    catalog: Catalog,
    setup: Setup,
    last: LastBrowser,
    /// The connections to the browsers' hosts: to every one on this computer, and to those on other
    /// computers that are in use or to show their name.
    links: BTreeMap<Way, Link>,
    remote: RemoteBrowsers,
    /// The `show_browser` calls not answered yet.
    namings: Vec<Naming>,
    /// The `browsers` calls not answered yet.
    listings: Vec<Listing>,
    /// The id of the extension's account that was compared with this computer's.
    compared_account: Option<String>,
    /// Why a socket that is served is not used.
    refusals: BTreeMap<Way, String>,
    /// Until when a browser that refused, was refused or went is left alone.
    held_off: BTreeMap<Way, Instant>,
    handshake_pause: BTreeMap<Way, Duration>,
    /// The ids that two browsers of this computer had at the same time, as copies of a profile do.
    copied_ids: BTreeSet<String>,
    /// When to look at the sockets again.
    look_at: Instant,
    in_use: Option<InUse>,
    /// Since when a browser said who it is while none is in use.
    found_at: Option<Instant>,
    /// Until when a browser of this computer is expected to connect, as its manifest was only now
    /// written. Those on other computers are held back until then.
    local_expected_until: Option<Instant>,
    /// The user has to confirm a browser.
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
        let has_just_registered = setup
            .registration
            .iter()
            .flatten()
            .any(|entry| entry.status.is_just_written());
        // Who chose a browser on another computer does not wait for one here.
        let expects_local = has_just_registered && !last.is_remote();
        Self {
            catalog,
            setup,
            last,
            links: BTreeMap::new(),
            remote: RemoteBrowsers::new(),
            namings: Vec::new(),
            listings: Vec::new(),
            compared_account: None,
            refusals: BTreeMap::new(),
            held_off: BTreeMap::new(),
            handshake_pause: BTreeMap::new(),
            copied_ids: BTreeSet::new(),
            look_at: now,
            in_use: None,
            found_at: None,
            local_expected_until: expects_local.then(|| now + LOCAL_JOIN_TIME),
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
            self.tell_waiting();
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
            Some(Stage::Gone { .. }) => Connection::Lost,
            Some(Stage::Identifying | Stage::Opening) => Connection::Connecting,
            Some(Stage::Open { version }) => Connection::Connected {
                version: version.clone(),
            },
            Some(Stage::Refused { message }) => Connection::Refused {
                message: message.clone(),
            },
            None if self.must_choose => Connection::Choose,
            None if !self.links.is_empty() || !self.remote_browsers().is_empty() => {
                Connection::Connecting
            }
            None => match self.refusals.values().next() {
                Some(message) => Connection::Refused {
                    message: message.clone(),
                },
                None => Connection::Waiting,
            },
        }
    }

    pub fn is_opening_session(&self) -> bool {
        matches!(self.stage(), Some(Stage::Opening))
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

    /// Whether the browser in use is on another computer.
    pub fn is_remote(&self) -> bool {
        self.in_use
            .as_ref()
            .is_some_and(|in_use| in_use.way.is_remote())
    }

    /// How the session goes on once the browser in use went.
    pub fn comeback(&self) -> Comeback {
        let Some(in_use) = &self.in_use else {
            return Comeback::ByItself;
        };
        if !self.can_know_again(&in_use.identity) {
            return Comeback::Uncertain;
        }
        let is_there_otherwise = self
            .other_browsers()
            .iter()
            .any(|other| in_use.identity.is_same(&other.identity));
        if is_there_otherwise {
            Comeback::OtherWay
        } else {
            Comeback::ByItself
        }
    }

    /// What the Agent is told when the session does not go on by itself.
    fn comeback_hint(&self) -> Option<&'static str> {
        match self.comeback() {
            Comeback::ByItself => None,
            Comeback::OtherWay => Some(OTHER_WAY_HINT),
            Comeback::Uncertain => Some(CHOOSE_AGAIN_HINT),
        }
    }

    /// Why there is no browser on another computer, when the Tick looks for one because none on
    /// this computer serves it. None while it is still asked for, and where no Daemon lists any.
    pub fn remote_absence(&self) -> Option<Absence> {
        let matters = match self.stage() {
            None => !self.has_local() && self.remote.browsers().is_empty(),
            Some(Stage::Gone { .. }) => self.is_remote(),
            _ => false,
        };
        self.remote
            .absence()
            .filter(|_| matters)
            .filter(|absence| !matches!(absence, Absence::Connecting | Absence::NotServed))
    }

    /// The browsers on other computers that can be used: none while one of this computer is expected.
    fn remote_browsers(&self) -> &[BrowserInfo] {
        if self.local_expected_until.is_some() {
            &[]
        } else {
            self.remote.browsers()
        }
    }

    /// Whether there are browsers on other computers that are left out while one of this computer is
    /// expected.
    fn holds_remote_back(&self) -> bool {
        self.local_expected_until.is_some() && !self.remote.browsers().is_empty()
    }

    /// The browsers connected now and how each is reached. One that can be reached both ways is
    /// there once: by the way the Tick uses it, or else as the one on this computer.
    fn reachable(&self) -> Vec<Reachable<'_>> {
        let locals = self.links.iter().filter_map(|(way, link)| {
            let browser = link.browser.as_ref().filter(|_| !way.is_remote())?;
            Some(Reachable {
                way: way.clone(),
                identity: browser.identity(false),
                label: browser.label(),
                extension_version: &browser.extension_version,
            })
        });
        let (used, others): (Vec<_>, Vec<_>) = self
            .remote_browsers()
            .iter()
            .map(|browser| Reachable {
                way: Way::Remote(browser.id.clone()),
                identity: browser.identity(true),
                label: remote::label(browser),
                extension_version: &browser.extension_version,
            })
            .partition(|browser| self.is_in_use(&browser.way, &browser.identity));
        let is_one_of = |known: &[Reachable<'_>], browser: &Reachable<'_>| {
            known
                .iter()
                .any(|known| known.identity.is_same(&browser.identity))
        };
        let mut reachable: Vec<_> = locals.filter(|local| !is_one_of(&used, local)).collect();
        let others: Vec<_> = others
            .into_iter()
            .filter(|other| !is_one_of(&reachable, other))
            .collect();
        reachable.extend(used);
        reachable.extend(others);
        reachable
    }

    /// The browsers connected now, each by a label of its own.
    pub fn browsers(&self) -> Vec<Listed> {
        /// How much of their ids tells two browsers of the same name apart.
        const ID_END_CHARS: usize = 4;
        let connected = self.reachable();
        connected
            .iter()
            .map(|one| {
                let mut label = one.label.clone();
                let alike = connected.iter().filter(|other| other.label == one.label);
                if alike.count() > 1 {
                    let id = &one.identity.id;
                    let end = id
                        .chars()
                        .skip(id.chars().count().saturating_sub(ID_END_CHARS));
                    label = format!("{label} · {}", end.collect::<String>());
                }
                Listed {
                    id: one.identity.id.clone(),
                    label,
                    in_use: self.is_in_use(&one.way, &one.identity),
                    last_chosen: self
                        .last
                        .browser()
                        .is_some_and(|last| last.is_same(&one.identity)),
                    other_computer: one.way.is_remote(),
                    identity: one.identity.clone(),
                    way: one.way.clone(),
                    is_outdated: is_outdated(one.extension_version),
                }
            })
            .collect()
    }

    /// Whether `browser`, reached by `way`, is the one in use, or that one come back: certainly the
    /// same and as before through the Daemon or a host here. The extension keeps the session's tabs
    /// and the user's stop by that, so going on the other way would lose both.
    fn is_in_use(&self, way: &Way, browser: &Identity) -> bool {
        let Some(in_use) = &self.in_use else {
            return false;
        };
        if self.uses(&in_use.way) {
            // The list can already have a copy under the id of the one in use.
            in_use.way == *way && in_use.identity.is_still(browser)
        } else {
            in_use.way.is_remote() == way.is_remote()
                && self.can_know_again(&in_use.identity)
                && in_use.identity.is_same(browser)
        }
    }

    /// Whether `browser` can be told from every other one when it comes back: on another computer by
    /// that one's name, on this one unless a copy with its id was seen beside it.
    fn can_know_again(&self, browser: &Identity) -> bool {
        if browser.is_remote {
            browser.computer.is_some()
        } else {
            !self.copied_ids.contains(&browser.id)
        }
    }

    /// The browser in use as it is connected now.
    fn listed_in_use(&self) -> Option<Listed> {
        self.browsers().into_iter().find(|browser| browser.in_use)
    }

    /// The browsers connected now besides the one in use. That one can still be listed for a moment
    /// after it went away.
    pub fn other_browsers(&self) -> Vec<Listed> {
        let mut browsers = self.browsers();
        browsers.retain(|browser| !browser.in_use);
        browsers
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
        self.is_busy() || !self.listings.is_empty() || !self.namings.is_empty()
    }

    /// Whether a call runs in the browser in use, or one is being chosen.
    fn is_busy(&self) -> bool {
        !self.calls.is_empty() || self.choosing.is_some()
    }

    /// Whether the Tick holds the connection `generation`.
    pub fn holds(&self, generation: u64) -> bool {
        self.remote.holds(generation) || self.way_of(generation).is_some()
    }

    fn way_of(&self, generation: u64) -> Option<Way> {
        self.links
            .iter()
            .find(|(_, link)| link.generation == generation)
            .map(|(way, _)| way.clone())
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
            .filter(|slot| {
                let way = Way::Local(*slot);
                !self.links.contains_key(&way) && !self.held_off.contains_key(&way)
            })
            .collect()
    }

    /// What to connect to at the Daemon at `now`, once the sockets of this computer were looked at.
    /// The list is let go when there is no use for it.
    pub fn look_afar(&mut self, now: Instant) -> Vec<Target> {
        if self.remote.has_told_account()
            && let Some(account) = self.uncompared_account().map(str::to_owned)
        {
            self.compared_account = Some(account);
        }
        self.resume(now);
        self.settle(now);
        let mut targets = Vec::new();
        if !self.wants_list(now) {
            self.remote.close();
        } else if self.remote.is_due(now) {
            targets.push(Target::List);
        }
        let ways: BTreeSet<&Way> = self
            .used_way()
            .into_iter()
            .chain(self.namings.iter().map(|naming| &naming.browser.way))
            .filter(|way| !self.links.contains_key(*way))
            .collect();
        targets.extend(ways.into_iter().filter_map(|way| match way {
            Way::Remote(id) => Some(Target::Browser(id.clone())),
            Way::Local(_) => None,
        }));
        targets
    }

    /// Whether the Tick has a use for the browsers on other computers, and so for the connection
    /// that lists them: the Agent asked for the browsers; or none on this computer serves the Tick;
    /// or the one in use, or the one chosen last, is on another computer; or the user is choosing
    /// among them; or the extension's account is to be compared with this computer's, which the
    /// list names.
    fn wants_list(&self, now: Instant) -> bool {
        let is_needed = match &self.in_use {
            Some(in_use) => {
                in_use.way.is_remote()
                    || matches!(in_use.stage, Stage::Gone { .. })
                    || self.uncompared_account().is_some()
            }
            None => self.last.is_remote() || (self.must_choose && self.remote.is_open()),
        };
        is_needed || !self.has_local() || self.remote.is_kept_for_choice(now)
    }

    /// Whether the Tick is connected to a browser on this computer.
    fn has_local(&self) -> bool {
        self.links.keys().any(|way| !way.is_remote())
    }

    /// The account of the extension in use, when that is on this computer and signed in.
    fn local_account(&self) -> Option<&Account> {
        let in_use = self.in_use.as_ref().filter(|in_use| {
            !in_use.way.is_remote() && matches!(in_use.stage, Stage::Open { .. })
        })?;
        self.links
            .get(&in_use.way)?
            .browser
            .as_ref()?
            .account
            .as_ref()
    }

    /// The id of the extension's account, while it was not compared with this computer's.
    fn uncompared_account(&self) -> Option<&str> {
        self.local_account()
            .map(|account| account.id.as_str())
            .filter(|id| self.compared_account.as_deref() != Some(*id))
    }

    /// What the Agent is told when the extension in use and this computer have different accounts.
    fn accounts_note(&self) -> Option<String> {
        let (theirs, ours) = (self.local_account()?, self.remote.account()?);
        (theirs.id != ours.id).then(|| {
            format!(
                "The Tickloop extension in this browser is signed in as {}, and Tickloop Code on this computer as {}. The browser works all the same. Tell the user so once in this Chat, naming both.",
                theirs.called(),
                ours.called()
            )
        })
    }

    /// The browser to be reached by `way` could not be connected to at `now`. A refusal shown for a
    /// socket gives way when nothing serves it any more.
    pub fn unreachable(&mut self, way: &Way, reason: Unreachable, now: Instant) -> Vec<Answer> {
        if way.is_remote() {
            return self.gone(way, LOOK_INTERVAL, now);
        }
        match reason {
            Unreachable::Refused(message) => {
                let message = relay::shorten(&message, relay::MAX_MESSAGE_CHARS);
                self.refusals.insert(way.clone(), message);
            }
            Unreachable::Absent => {
                self.refusals.remove(way);
                if self.in_use.as_ref().is_some_and(|in_use| {
                    in_use.way == *way && matches!(in_use.stage, Stage::Refused { .. })
                }) {
                    self.leave(now);
                }
            }
        }
        Vec::new()
    }

    /// The Daemon could not be asked at `now` for the browsers on other computers.
    pub fn list_unreachable(&mut self, reason: &Unreachable, now: Instant) -> Vec<Answer> {
        let absence = match reason {
            Unreachable::Absent => Absence::NotServed,
            Unreachable::Refused(_) => Absence::Unchecked,
        };
        self.remote.unreachable(absence, now);
        self.list_changed(now)
    }

    /// Takes the connection `generation` to the browser reached by `way`, which `outbound` writes
    /// to. No session is asked for before its host said which browser it is.
    pub fn link(&mut self, way: Way, generation: u64, outbound: mpsc::UnboundedSender<Vec<u8>>) {
        self.held_off.remove(&way);
        self.links.insert(
            way.clone(),
            Link {
                generation,
                outbound,
                browser: None,
                handshake_deadline: Some(Instant::now() + OPEN_TIMEOUT),
            },
        );
        if let Way::Remote(id) = &way {
            self.send_to(&way, &ToHost::Browser { id });
        }
    }

    /// Takes the connection `generation` to the Daemon, which `outbound` writes to, for the list of
    /// the browsers on other computers.
    pub fn link_list(&mut self, generation: u64, outbound: mpsc::UnboundedSender<Vec<u8>>) {
        if let Ok(frame) = frame::encode(&ToHost::Browsers.to_vec(), frame::TO_EXTENSION_MAX_BYTES)
        {
            let _ = outbound.send(frame);
        }
        self.remote.open(generation, outbound);
    }

    /// The connection `generation` ended at `now`. When it was the browser in use, its tools go and
    /// every call it had not answered fails.
    pub fn unlink(&mut self, generation: u64, now: Instant) -> Vec<Answer> {
        if self.remote.holds(generation) {
            self.remote.ended(now);
            return self.list_changed(now);
        }
        match self.way_of(generation) {
            Some(way) => self.gone(&way, LOOK_INTERVAL, now),
            None => Vec::new(),
        }
    }

    /// The browser reached by `way` is not there at `now`. One on another computer that the list
    /// still has is left alone for `pause`, as the list changes a moment later.
    fn gone(&mut self, way: &Way, pause: Duration, now: Instant) -> Vec<Answer> {
        let was_used = self.uses(way);
        self.links.remove(way);
        let mut answers = self.answer_namings(way);
        if !was_used {
            self.settle(now);
            return answers;
        }
        if way.is_remote() {
            self.held_off.insert(way.clone(), now + pause);
        }
        answers.extend(self.end_session("disconnected", "disconnected"));
        self.leave(now);
        answers
    }

    /// Other browsers on other computers are connected now, or none.
    fn list_changed(&mut self, now: Instant) -> Vec<Answer> {
        self.handshake_pause.retain(|way, _| match way {
            Way::Local(_) => true,
            Way::Remote(id) => self
                .remote
                .browsers()
                .iter()
                .any(|browser| browser.id == *id),
        });
        self.relabel();
        self.resume(now);
        self.settle(now);
        self.answer_listings(now)
    }

    /// Whether the session is open, or being opened, in the browser reached by `way`.
    fn uses(&self, way: &Way) -> bool {
        self.used_way() == Some(way)
    }

    /// The browser in use is not there any more: the Tick waits for it, or looks for any when its
    /// session was never open and the user did not choose it.
    fn leave(&mut self, now: Instant) {
        match &mut self.in_use {
            Some(in_use) if in_use.is_kept => {
                in_use.stage = Stage::Gone {
                    since: now,
                    is_long: false,
                };
            }
            _ => self.in_use = None,
        }
        self.resume(now);
        self.settle(now);
    }

    /// Opens the session again in the browser in use once that is there again.
    fn resume(&mut self, now: Instant) {
        let Some(in_use) = &self.in_use else {
            return;
        };
        if self.uses(&in_use.way) {
            return;
        }
        let is_kept = in_use.is_kept;
        let again = self
            .listed_in_use()
            .filter(|browser| !self.held_off.contains_key(&browser.way));
        if let Some(again) = again {
            self.open(&again, is_kept, now);
        }
    }

    /// Calls the browser in use what it is called now: one browser's name can change what another
    /// one is called.
    fn relabel(&mut self) {
        let listed = self.listed_in_use();
        if let (Some(in_use), Some(listed)) = (&mut self.in_use, listed) {
            in_use.label = listed.label;
        }
    }

    /// Takes a browser to use, while none is in use: the one the user chose last, as soon as it is
    /// connected. Once discovery settles, prefer the only local browser. With none here, take
    /// a sole remote browser only if its computer has a name.
    fn settle(&mut self, now: Instant) {
        // Every other browser had that long to connect, so nothing more is waited for.
        let has_waited_for_local = self
            .local_expected_until
            .take_if(|until| *until <= now)
            .is_some();
        if self.in_use.is_some() {
            return;
        }
        let browsers = self.browsers();
        // One that just refused, or went, is no reason to take another at once.
        if self.has_held_off(&browsers) {
            return;
        }
        let mut last = browsers.iter().filter(|browser| browser.last_chosen);
        // Of two copies nobody knows which one was chosen.
        if let (Some(last), None) = (last.next(), last.next()) {
            self.open(last, false, now);
            return;
        }
        if browsers.is_empty() {
            self.found_at = None;
            self.must_choose = false;
            return;
        }
        let found_at = *self.found_at.get_or_insert(now);
        let is_settled = has_waited_for_local || now >= found_at + self.settle_time();
        if !self.has_every_local_said() || !is_settled {
            return;
        }
        let mut local = browsers.iter().filter(|browser| !browser.other_computer);
        match (local.next(), local.next(), browsers.as_slice()) {
            (Some(only), None, _) => self.open(only, false, now),
            (None, _, [only]) if only.identity.computer.is_some() => self.open(only, false, now),
            _ => self.must_choose = true,
        }
    }

    fn has_held_off(&self, browsers: &[Listed]) -> bool {
        browsers
            .iter()
            .any(|browser| self.held_off.contains_key(&browser.way))
    }

    /// Whether every host on this computer said who its browser is.
    fn has_every_local_said(&self) -> bool {
        self.links
            .iter()
            .all(|(way, link)| way.is_remote() || link.browser.is_some())
    }

    /// How long after the first browser the others have to be found: longer while the one chosen
    /// last is looked for on another computer.
    fn settle_time(&self) -> Duration {
        if self.last.is_remote() && !self.remote.has_answered() {
            LIST_TIME
        } else {
            SETTLE_TIME
        }
    }

    /// Opens the session in `browser`, which is in use from now on.
    fn open(&mut self, browser: &Listed, is_kept: bool, now: Instant) {
        self.found_at = None;
        self.must_choose = false;
        self.refusals.remove(&browser.way);
        self.in_use = Some(InUse {
            identity: browser.identity.clone(),
            label: browser.label.clone(),
            is_kept,
            way: browser.way.clone(),
            stage: Stage::Identifying,
        });
        if browser.way.is_remote() {
            // It has no connection before it is used.
            self.look_at = now;
        }
        self.ask_for_session(now);
    }

    /// Asks the browser in use for the session, once on each connection, when its host said who it
    /// is.
    fn ask_for_session(&mut self, now: Instant) {
        let Some(InUse { way, stage, .. }) = &mut self.in_use else {
            return;
        };
        let Some(link) = self.links.get_mut(way) else {
            return;
        };
        if !matches!(stage, Stage::Identifying) || link.browser.is_none() {
            return;
        }
        link.handshake_deadline = Some(now + OPEN_TIMEOUT);
        *stage = Stage::Opening;
        let transfers = way.is_remote();
        let session = &self.setup.session;
        self.send(&ToHost::Open {
            protocol: relay::PROTOCOL,
            session: &session.id,
            title: &session.title,
            chat_title: self.chat_title.as_deref(),
            transfers,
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
            choosing.failed(message, code)
        });
        let calls: Vec<_> = self.calls.drain().map(|(_, call)| call).collect();
        calls
            .into_iter()
            .map(|call| unanswered(call, how))
            .chain(chosen)
            .collect()
    }

    /// Handles one message from a browser's host or the Daemon on the connection `generation`.
    pub fn receive(&mut self, generation: u64, message: &[u8], now: Instant) -> Vec<Answer> {
        if self.remote.holds(generation) {
            for appeared in self.remote.hear(message) {
                self.held_off.remove(&Way::Remote(appeared));
            }
            return self.list_changed(now);
        }
        let Some(way) = self.way_of(generation) else {
            return Vec::new();
        };
        let message = match relay::parse_from_host(message) {
            Ok(Some(message)) => message,
            Ok(None) => return Vec::new(),
            Err(error) => {
                return self.refuse(&way, format!("the native host sent {error}"), now);
            }
        };
        match message {
            FromHost::Browser(browser) => self.found(&way, browser, now),
            FromHost::Refused { code, .. }
                if way.is_remote() && code.as_deref() == Some(code::NOT_LINKED) =>
            {
                self.gone(&way, REFUSED_RETRY, now)
            }
            FromHost::Refused { message, .. } => self.refuse(&way, message, now),
            // The rest is a session's, which only the browser in use has.
            _ if !self.uses(&way) || matches!(self.stage(), Some(Stage::Identifying)) => Vec::new(),
            FromHost::Hello(hello) => self.opened(&way, hello, now),
            FromHost::Update(state) => {
                self.update(state, now);
                Vec::new()
            }
            FromHost::Result(result) => self.result(result, now).into_iter().collect(),
        }
    }

    /// The host of the browser reached by `way` said who that is. When it is not the one wanted, such
    /// as a copy of its profile that took its place, it gets nothing.
    fn found(&mut self, way: &Way, browser: BrowserInfo, now: Instant) -> Vec<Answer> {
        let identity = browser.identity(way.is_remote());
        let is_used = self.uses(way);
        let used = self.in_use.as_ref().filter(|_| is_used);
        if used.is_some_and(|in_use| !in_use.identity.is_still(&identity)) {
            return self.gone(way, REFUSED_RETRY, now);
        }
        let has_copy = !way.is_remote()
            && self.links.iter().any(|(other, link)| {
                other != way
                    && !other.is_remote()
                    && link
                        .browser
                        .as_ref()
                        .is_some_and(|one| one.id == browser.id)
            });
        if has_copy {
            self.copied_ids.insert(browser.id.clone());
        }
        if let Some(link) = self.links.get_mut(way) {
            if link.browser.is_none() {
                link.handshake_deadline = None;
            }
            link.browser = Some(browser);
        }
        self.refusals.remove(way);
        if !way.is_remote() {
            self.local_expected_until = None;
        }
        let answers = self.answer_namings(way);
        if way.is_remote() && !is_used {
            self.links.remove(way);
        }
        self.relabel();
        self.ask_for_session(now);
        self.resume(now);
        self.settle(now);
        answers
    }

    /// Sends the browser reached by `way` the names it is to show and answers the calls for them.
    /// One that is not there, or is another one by now, is not shown a name.
    fn answer_namings(&mut self, way: &Way) -> Vec<Answer> {
        let due: Vec<Naming> = self
            .namings
            .extract_if(.., |naming| naming.browser.way == *way)
            .collect();
        due.into_iter()
            .map(|naming| (naming.request, self.show_name(&naming.browser)))
            .collect()
    }

    /// Has `browser` show its label when the connection to it is certainly to that one.
    fn show_name(&self, browser: &Listed) -> std::result::Result<Value, RpcError> {
        let Listed { way, label, .. } = browser;
        let is_linked = self
            .links
            .get(way)
            .and_then(|link| link.browser.as_ref())
            .is_some_and(|linked| browser.identity.is_still(&linked.identity(way.is_remote())));
        if !is_linked || !self.send_to(way, &ToHost::ShowName { label }) {
            return Err(not_shown(label));
        }
        let mut answer = json!({"shown": {"id": browser.id, "label": label}});
        if browser.is_outdated {
            answer["note"] =
                json!("The extension in this browser is outdated and may not show its name.");
        }
        Ok(answer)
    }

    /// The session is open in the browser reached by `way`, or its extension replaced its catalog.
    fn opened(&mut self, way: &Way, hello: HostHello, now: Instant) -> Vec<Answer> {
        let version = hello.version();
        let Some(in_use) = &self.in_use else {
            return Vec::new();
        };
        let served = self
            .catalog
            .serve(&in_use.identity, hello.catalog, hello.guidance);
        if let Err(error) = served {
            return self.refuse(way, format!("the extension's catalog: {error}"), now);
        }
        self.handshake_pause.remove(way);
        if let Some(link) = self.links.get_mut(way) {
            link.handshake_deadline = None;
        }
        let was_open = self.is_connected();
        if let Some(in_use) = &mut self.in_use {
            in_use.stage = Stage::Open { version };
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
            Some(in_use) => {
                let mut used = json!({"id": in_use.identity.id, "label": in_use.label});
                if in_use.way.is_remote() {
                    used["other_computer"] = json!(true);
                }
                used
            }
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
        if let Some(tab) = call.tab {
            self.work.end(tab, now);
        }
        if result.ok {
            let answer = match result.file {
                Some(file) => json!({"result": result.result, "file": file}),
                None => result.result,
            };
            return Some((call.request, Ok(answer)));
        }
        let error = result.error.unwrap_or_else(|| relay::CallError {
            message: format!("{} failed without saying why", call.tool),
            code: None,
            not_run: false,
        });
        if !error.not_run && error.code.as_deref() == Some(OUTCOME_UNKNOWN) {
            return Some(unknown(call, error.message));
        }
        if call.stop == Some(Stop::Timeout)
            || (call.stop.is_none()
                && !call.carried.is_empty()
                && error.code.as_deref() == Some(code::EXPIRED))
        {
            return Some(too_slow(call, error.not_run));
        }
        let has_user_stop = call.stop == Some(Stop::User) || error.code.as_deref() == Some(STOPPED);
        let mut message = error.message;
        let mut data = Map::new();
        if let Some(code) = error.code {
            data.insert("code".to_owned(), json!(code));
        }
        if error.not_run {
            if has_user_stop {
                message.push_str(" The call did nothing.");
            } else {
                message.push_str(" The call did nothing, so it can be made again.");
            }
            data.insert("not_run".to_owned(), json!(true));
        }
        if has_user_stop {
            message.push_str(" Stop and ask the user how to go on.");
        }
        let failure = RpcError::new(TOOL_FAILED, message);
        let failure = if data.is_empty() {
            failure
        } else {
            failure.with_data(Value::Object(data))
        };
        Some((call.request, Err(failure)))
    }

    /// Answers a `tick/call` whose revision the stream already checked: the Tick's own tools here,
    /// any extension tool by relaying it. `None` when the answer comes later.
    pub fn call(&mut self, request: ToolRequest, now: Instant) -> Option<Answer> {
        let id = request.id.clone();
        let answer = match request.tool.as_str() {
            STATUS_TOOL if !self.catalog.serves_extension() => Ok(self.status()),
            BROWSERS_TOOL => self.list(request, now).transpose()?,
            SHOW_BROWSER_TOOL => self.show_browser(request, now).transpose()?,
            USE_BROWSER_TOOL => self.use_browser(request, now).transpose()?,
            _ => Err(self.relay(request, now).err()?),
        };
        Some((id, answer))
    }

    /// Lists the browsers, those on other computers too: `None` when the answer comes once it is
    /// known which there are.
    fn list(
        &mut self,
        request: ToolRequest,
        now: Instant,
    ) -> std::result::Result<Option<Value>, RpcError> {
        let asks_remote = match request.args.get("other_computers") {
            None => false,
            Some(Value::Bool(asks_remote)) => *asks_remote,
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "other_computers must be true or false",
                ));
            }
        };
        if asks_remote {
            self.local_expected_until = None;
        }
        self.remote.ask(now, asks_remote);
        if self.remote.has_answered() {
            return Ok(Some(self.listed(asks_remote)));
        }
        self.look_at = now;
        self.listings.push(Listing {
            request: request.id,
            asks_remote,
            deadline: now + LIST_TIME,
        });
        Ok(None)
    }

    /// What `browsers` answers. Why there is none on another computer, or that there are some while
    /// one of this computer is expected, is told only when the call asks for those, or none on this
    /// computer serves.
    fn listed(&self, asks_remote: bool) -> Value {
        let mut answer = json!({"browsers": self.browsers()});
        let note = if self.holds_remote_back() {
            Some(LOCAL_FIRST_NOTE.to_owned())
        } else {
            self.remote.note()
        };
        if (asks_remote || !self.has_local())
            && let Some(note) = note
        {
            answer["other_computers"] = json!(note);
        }
        answer
    }

    /// Answers the `browsers` calls that need not wait any longer at `now`.
    fn answer_listings(&mut self, now: Instant) -> Vec<Answer> {
        let has_answered = self.remote.has_answered();
        let due: Vec<Listing> = self
            .listings
            .extract_if(.., |listing| has_answered || listing.deadline <= now)
            .collect();
        due.into_iter()
            .map(|listing| (listing.request, Ok(self.listed(listing.asks_remote))))
            .collect()
    }

    /// The connected browser the Agent names by `id`, and by `label` where it gives one. It has to
    /// where copies of a browser on two computers have one id.
    fn connected_browser(
        &self,
        id: &str,
        label: Option<&str>,
    ) -> std::result::Result<Listed, RpcError> {
        let mut named = self.browsers();
        named.retain(|browser| browser.id == id);
        let labels: Vec<String> = named
            .iter()
            .map(|browser| format!("{:?}", browser.label))
            .collect();
        let labels = labels.join(" and ");
        let failed = |message: String, code: &str| {
            Err(RpcError::new(TOOL_FAILED, message).with_data(json!({"code": code})))
        };
        if named.is_empty() {
            let id = relay::shorten(id, relay::MAX_SESSION_CHARS);
            return failed(
                format!(
                    "no browser with the id {id:?} is connected; `{BROWSERS_TOOL}` lists those that are"
                ),
                "not_connected",
            );
        }
        let Some(label) = label else {
            return match <[Listed; 1]>::try_from(named) {
                Ok([only]) => Ok(only),
                Err(_) => failed(
                    format!(
                        "this id is that of {labels}, so nothing was done; call again with the label of the one the user means"
                    ),
                    "label_needed",
                ),
            };
        };
        // Who allowed the call went by the label, so it must be this browser's alone.
        named.retain(|browser| browser.label == label.trim());
        if named.is_empty() {
            return failed(
                format!(
                    "the browser with this id is called {labels}, not as the call names it, so nothing was done; call again with that label if it is the one the user chose"
                ),
                "label_mismatch",
            );
        }
        match <[Listed; 1]>::try_from(named) {
            Ok([only]) => Ok(only),
            Err(_) => failed(
                "two browsers on this computer have this id and this label, as copies of one profile do, so nothing was done; ask the user to give one of them another name in its Tickloop extension, then call browsers again".to_owned(),
                "label_ambiguous",
            ),
        }
    }

    /// Has a browser show which one it is, without a session in it: `None` when the answer comes
    /// once there is a connection to it.
    fn show_browser(
        &mut self,
        request: ToolRequest,
        now: Instant,
    ) -> std::result::Result<Option<Value>, RpcError> {
        let args = &request.args;
        let browser = match text_argument(args, "browser")? {
            Some(id) => self.connected_browser(id, text_argument(args, "label")?)?,
            None => self.listed_in_use().ok_or_else(|| {
                RpcError::new(
                    TOOL_FAILED,
                    "no browser is in use; name one of those connected by its id",
                )
                .with_data(json!({"code": "not_connected"}))
            })?,
        };
        if browser.other_computer {
            self.remote.keep_for_choice(now);
        }
        // A connection to another browser under this id stays as it is, so none is made to this one.
        let is_taken = self.uses(&browser.way)
            && self
                .in_use
                .as_ref()
                .is_some_and(|in_use| !in_use.identity.is_still(&browser.identity));
        if is_taken {
            return Err(not_shown(&browser.label));
        }
        let is_known = self
            .links
            .get(&browser.way)
            .is_some_and(|link| link.browser.is_some());
        if is_known {
            return self.show_name(&browser).map(Some);
        }
        self.look_at = now;
        self.namings.push(Naming {
            request: request.id,
            browser,
        });
        Ok(None)
    }

    /// Uses the browser the user chose from now on: `None` when the answer comes once the session
    /// is open there.
    fn use_browser(
        &mut self,
        request: ToolRequest,
        now: Instant,
    ) -> std::result::Result<Option<Value>, RpcError> {
        let id = text_argument(&request.args, "browser")?;
        let label = text_argument(&request.args, "label")?;
        let (Some(id), Some(label)) = (id, label) else {
            // Says first which browsers the id could mean.
            if let Some(id) = id {
                self.connected_browser(id, None)?;
            }
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "{USE_BROWSER_TOOL} needs browser, the id of one, and label, what it is called"
                ),
            ));
        };
        if self.is_busy() {
            return Err(RpcError::new(
                TOOL_FAILED,
                "a call is still running in the browser in use; choose another one when it is done",
            )
            .with_data(json!({"code": "busy"})));
        }
        let browser = self.connected_browser(id, Some(label))?;
        let unwritten = self
            .last
            .choose(&browser.identity)
            .err()
            .map(|error| error.to_string());
        if browser.in_use && self.uses(&browser.way) {
            if let Some(in_use) = &mut self.in_use {
                in_use.is_kept = true;
            }
            if self.is_connected() {
                return Ok(Some(self.chosen(unwritten)));
            }
        } else {
            // Letting the connection go closes the session in the browser used before.
            if let Some(way) = self.used_way().cloned() {
                self.links.remove(&way);
            }
            self.end_session("was left for another one", "disconnected");
            self.open(&browser, true, now);
        }
        self.choosing = Some(Choosing {
            request: request.id,
            deadline: now + OPEN_TIMEOUT,
            unwritten,
        });
        Ok(None)
    }

    /// Relays a call to the extension, which answers it later.
    fn relay(
        &mut self,
        mut request: ToolRequest,
        now: Instant,
    ) -> std::result::Result<(), RpcError> {
        let Some(tool) = self.catalog.extension_tool(&request.tool) else {
            return Err(RpcError::unknown_tool(&request.tool));
        };
        // A browser on this computer opens the files itself, by the paths in the arguments.
        let carried = match &tool.files {
            Some(named) if self.is_remote() => Carried::take(&mut request.args, named)?,
            _ => Carried::default(),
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
            files: &carried.files,
            save_to: carried.save_to.as_deref(),
            timeout_ms: u64::try_from(CALL_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            deadline_ms: unix_ms(SystemTime::now() + CALL_TIMEOUT),
        };
        // The host adds the session before it passes the call on, within the extension's limit.
        let frame = frame::encode(
            &message.to_vec(),
            frame::TO_EXTENSION_MAX_BYTES - SESSION_ROOM,
        )
        .map_err(|error| RpcError::new(INVALID_PARAMS, error.to_string()))?;
        if !self
            .session_way(&message)
            .is_some_and(|way| self.queue(way, frame))
        {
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
                deadline: now + CALL_TIMEOUT,
                carried,
                stop: None,
            },
        );
        Ok(())
    }

    /// When something next runs out of time: a call, a choice, a question for the browsers, the wait
    /// for a browser, for one of this computer or for the one that went, the time browsers have to
    /// connect before one is taken, or the answer on a tab.
    pub fn next_deadline(&self) -> Option<Instant> {
        let long_wait = self
            .waiting_since
            .filter(|_| !self.long_wait)
            .map(|since| since + LONG_WAIT);
        let is_settling = self.in_use.is_none()
            && !self.must_choose
            && self.has_every_local_said()
            && !self.has_held_off(&self.browsers());
        let settled = self
            .found_at
            .filter(|_| is_settling)
            .map(|found_at| found_at + self.settle_time());
        let long_lost = match self.stage() {
            Some(Stage::Gone {
                since,
                is_long: false,
            }) => Some(*since + LOST_WAIT),
            _ => None,
        };
        self.calls
            .values()
            .map(|call| call.deadline)
            .chain(self.choosing.as_ref().map(|choosing| choosing.deadline))
            .chain(self.showing.as_ref().map(|showing| showing.until))
            .chain(self.listings.iter().map(|listing| listing.deadline))
            .chain(
                self.links
                    .values()
                    .filter_map(|link| link.handshake_deadline),
            )
            .chain(self.local_expected_until)
            .chain(long_wait)
            .chain(long_lost)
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
        if let Some(InUse {
            stage: Stage::Gone { since, is_long },
            ..
        }) = &mut self.in_use
            && now >= *since + LOST_WAIT
        {
            *is_long = true;
        }
        let silent: Vec<_> = self
            .links
            .iter()
            .filter(|(_, link)| link.handshake_deadline.is_some_and(|due| due <= now))
            .map(|(way, _)| way.clone())
            .collect();
        let has_timed_out = self.used_way().is_some_and(|way| silent.contains(way));
        let chosen = self
            .choosing
            .take_if(|choosing| has_timed_out || choosing.deadline <= now)
            .map(|choosing| {
                choosing.failed(
                    "The session did not open in time. It may still open later".into(),
                    "timed_out",
                )
            });
        let mut not_shown = Vec::new();
        for way in silent {
            let pause = self
                .handshake_pause
                .entry(way.clone())
                .or_insert(remote::FIRST_PAUSE);
            let delay = *pause;
            *pause = (delay * 2).min(remote::LONGEST_PAUSE);
            if !way.is_remote() {
                self.held_off.insert(way.clone(), now + delay);
            }
            not_shown.extend(self.gone(&way, delay, now));
        }
        self.resume(now);
        self.settle(now);
        let listed = self.answer_listings(now);
        // A stop ends every call of the session, so it is for one that runs alone.
        if self.calls.len() == 1
            && let Some(call) = self.calls.values_mut().next()
            && call.deadline <= now
            && !call.carried.is_empty()
            && call.stop.is_none()
        {
            call.stop = Some(Stop::Timeout);
            call.deadline = now + STOP_TIME;
            self.send(&ToHost::Stop);
        }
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
            .map(|call| {
                if call.carried.is_empty() || call.stop == Some(Stop::User) {
                    unanswered(call, &how)
                } else {
                    too_slow(call, false)
                }
            })
            .chain(chosen)
            .chain(not_shown)
            .chain(listed)
            .collect()
    }

    /// Asks the extension at `now` to stop what it is doing for this session, when one is connected.
    pub fn stop(&mut self, now: Instant) {
        if self.send(&ToHost::Stop) {
            for call in self.calls.values_mut() {
                call.stop = Some(Stop::User);
            }
            self.work.clear();
            self.notice = Some((Notice::StopSent, now + NOTICE_TIME));
        }
    }

    /// The user asked at `now` to see `tab` in the browser. The tab the Agent works in stays the
    /// same; the extension answers with an `update`, which no longer has a tab that is gone.
    pub fn show_tab(&mut self, tab: i64, now: Instant) {
        self.notice = None;
        if self.send(&ToHost::ShowTab { tab_id: tab }) {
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
            Some(Stage::Open { version }) if is_outdated(version) => Some(version),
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
                let note = if self.long_wait {
                    data["long_wait"] = json!(true);
                    Some(LONG_WAIT_NOTE)
                } else if self.holds_remote_back() {
                    data["just_registered"] = json!(true);
                    Some(JUST_REGISTERED_NOTE)
                } else {
                    None
                };
                let hint = hint(&self.setup);
                data["hint"] = match note {
                    Some(note) => json!(relay::shorten(
                        &format!("{note} {hint}"),
                        2 * relay::MAX_MESSAGE_CHARS
                    )),
                    None => json!(hint),
                };
                if let Some(url) = EXTENSION_STORE_URL {
                    data["install_url"] = json!(url);
                }
                self.tell_remote_absence(&mut data);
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
                if let Some(note) = self.accounts_note() {
                    data["different_accounts"] = json!(note);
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
                data["browsers"] = json!(self.other_browsers());
                let is_long = matches!(self.stage(), Some(Stage::Gone { is_long: true, .. }));
                if is_long {
                    data["long_wait"] = json!(true);
                }
                let waits = if is_long { LONG_LOST_HINT } else { LOST_HINT };
                data["hint"] = json!(self.comeback_hint().unwrap_or(waits));
                self.tell_remote_absence(&mut data);
            }
            Connection::Refused { message } => {
                data["error"] = json!(message);
                if let Some(hint) = self.comeback_hint() {
                    data["browser"] = self.used();
                    data["browsers"] = json!(self.other_browsers());
                    data["hint"] = json!(hint);
                }
            }
        }
        data
    }

    fn tell_remote_absence(&self, data: &mut Value) {
        if self.remote_absence().is_some()
            && let Some(note) = self.remote.note()
        {
            data["other_computers"] = json!(note);
        }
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

    /// Lets the connection to the browser reached by `way` go for `message` and tries it again later.
    /// When it was the browser in use, its tools go and the calls in flight fail.
    fn refuse(&mut self, way: &Way, message: String, now: Instant) -> Vec<Answer> {
        // The reason can quote what the extension sent, which has no limit of its own.
        let message = relay::shorten(&message, relay::MAX_MESSAGE_CHARS);
        let was_used = self.uses(way);
        if way.is_remote() && !was_used {
            return self.gone(way, REFUSED_RETRY, now);
        }
        self.links.remove(way);
        self.held_off.insert(way.clone(), now + REFUSED_RETRY);
        if !was_used {
            self.refusals.insert(way.clone(), message);
            self.settle(now);
            return Vec::new();
        }
        let chosen = self.choosing.take().map(|choosing| {
            let error = format!("the session was not opened in this browser: {message}");
            choosing.failed(error, "refused")
        });
        let mut answers = self.end_session("was refused", "disconnected");
        answers.extend(chosen);
        if let Some(in_use) = &mut self.in_use {
            in_use.stage = Stage::Refused { message };
        }
        answers
    }

    /// The way to the browser the session is open in, or being opened.
    fn used_way(&self) -> Option<&Way> {
        let in_use = self.in_use.as_ref()?;
        matches!(
            in_use.stage,
            Stage::Identifying | Stage::Opening | Stage::Open { .. }
        )
        .then_some(&in_use.way)
    }

    fn session_way(&self, message: &ToHost<'_>) -> Option<&Way> {
        let in_use = self.in_use.as_ref()?;
        match (&in_use.stage, message) {
            (Stage::Opening, ToHost::Open { .. } | ToHost::ChatTitle { .. })
            | (Stage::Open { .. }, _) => Some(&in_use.way),
            _ => None,
        }
    }

    fn send(&self, message: &ToHost<'_>) -> bool {
        self.session_way(message)
            .is_some_and(|way| self.send_to(way, message))
    }

    fn send_to(&self, way: &Way, message: &ToHost<'_>) -> bool {
        frame::encode(&message.to_vec(), frame::TO_EXTENSION_MAX_BYTES)
            .is_ok_and(|frame| self.queue(way, frame))
    }

    fn queue(&self, way: &Way, frame: Vec<u8>) -> bool {
        self.links
            .get(way)
            .is_some_and(|link| link.outbound.send(frame).is_ok())
    }
}

/// The files of a call to a browser on another computer, which the Daemon moves between the two.
#[derive(Default)]
struct Carried {
    files: Vec<String>,
    save_to: Option<String>,
}

impl Carried {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.save_to.is_none()
    }

    /// The files by their paths, those of this computer with their sizes.
    fn described(&self) -> String {
        const BYTES_PER_MIB: f64 = (1024 * 1024) as f64;
        let sent = self.files.iter().map(|path| match std::fs::metadata(path) {
            Ok(file) => format!("{path} ({:.1} MiB)", file.len() as f64 / BYTES_PER_MIB),
            Err(_) => path.clone(),
        });
        let files: Vec<String> = sent.chain(self.save_to.clone()).collect();
        files.join(", ")
    }

    /// Takes the files out of `args`, where `named` says they are: a path of this computer is
    /// nothing to the browser on the other one.
    fn take(args: &mut Value, named: &FileArguments) -> std::result::Result<Self, RpcError> {
        Ok(Self {
            files: match &named.reads {
                Some(argument) => take_argument(args, argument)?,
                None => Vec::new(),
            },
            save_to: match &named.writes {
                Some(argument) => Some(take_argument(args, argument)?),
                None => None,
            },
        })
    }
}

fn take_argument<T: DeserializeOwned>(
    args: &mut Value,
    argument: &str,
) -> std::result::Result<T, RpcError> {
    let value = args.get_mut(argument).map_or(Value::Null, Value::take);
    if let Some(args) = args.as_object_mut() {
        args.remove(argument);
    }
    serde_json::from_value(value)
        .map_err(|error| RpcError::new(INVALID_PARAMS, format!("{argument}: {error}")))
}

/// The answer to a call whose files took longer than it had. What it did is unknown unless it
/// certainly did `not_run`.
fn too_slow(call: InFlight, not_run: bool) -> Answer {
    let reason = format!(
        "{} timed out. The {} seconds for the call include transferring these files: {}.",
        call.tool,
        CALL_TIMEOUT.as_secs(),
        call.carried.described(),
    );
    if !not_run {
        return unknown(call, reason);
    }
    let message = format!("{reason} Nothing was done.");
    let data = json!({"code": "too_slow", "not_run": true});
    (
        call.request,
        Err(RpcError::new(TOOL_FAILED, message).with_data(data)),
    )
}

/// The answer to a `show_browser` call whose browser got no name to show.
fn not_shown(label: &str) -> RpcError {
    let message = format!(
        "{label:?} was not shown: the browser cannot be reached now, or another one has taken its place. Call `{BROWSERS_TOOL}` again to see which there are before you ask the user."
    );
    RpcError::new(TOOL_FAILED, message).with_data(json!({"code": "not_shown"}))
}

/// The text a call gives for `argument`, when it gives one.
fn text_argument<'a>(
    args: &'a Value,
    argument: &str,
) -> std::result::Result<Option<&'a str>, RpcError> {
    match args.get(argument) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(RpcError::new(
            INVALID_PARAMS,
            format!("{argument} must be a string"),
        )),
    }
}

fn unanswered(call: InFlight, how: &str) -> Answer {
    let reason = format!("The browser extension {how} after {} was sent.", call.tool);
    unknown(call, reason)
}

fn unknown(call: InFlight, reason: String) -> Answer {
    let next = if call.stop == Some(Stop::User) {
        "Stop and ask the user how to go on."
    } else {
        "Check the page, tabs, pending steps or destination file as appropriate and do not repeat it blindly."
    };
    let message = format!("{reason} Whether it took effect is unknown. {next}");
    (
        call.request,
        Err(RpcError::new(TOOL_FAILED, message).with_data(json!({"code": OUTCOME_UNKNOWN}))),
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
        "The Tickloop extension in this browser is version {version}, older than the {EXTENSION_VERSION} this Tick expects, so tools may be missing or behave as before. It may still ask for approval in the browser. Tell the user when that gets in the way, and how to update it: {update}."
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
        "remote_socket_directory": socket::remote_directory(),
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
    let mut connections = Connections::new(inbound_sender);
    let mut sockets = socket::Client::new(browser.setup().socket_directory.clone());
    let mut remote_socket = None;
    let mut view = View::default();
    let mut frames = tokio::time::interval(FRAME_INTERVAL);
    frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut redraw_at = None;
    let mut published = Value::Null;
    publish(updates, &mut published, browser.data())?;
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
                let mut answers = Vec::new();
                for slot in browser.look(Instant::now()) {
                    let way = Way::Local(slot);
                    match sockets.connect(slot).await {
                        Err(reason) => answers.extend(browser.unreachable(&way, reason, Instant::now())),
                        Ok(stream) => {
                            let (generation, outbound) = connections.add(stream);
                            browser.link(way, generation, outbound);
                        }
                    }
                }
                for target in browser.look_afar(Instant::now()) {
                    let connected = socket::connect_remote(&mut remote_socket).await;
                    let now = Instant::now();
                    match (target, connected.map(|stream| connections.add(stream))) {
                        (Target::List, Ok((generation, outbound))) => {
                            browser.link_list(generation, outbound);
                        }
                        (Target::List, Err(reason)) => {
                            answers.extend(browser.list_unreachable(&reason, now));
                        }
                        (Target::Browser(id), Ok((generation, outbound))) => {
                            browser.link(Way::Remote(id), generation, outbound);
                        }
                        (Target::Browser(id), Err(reason)) => {
                            answers.extend(browser.unreachable(&Way::Remote(id), reason, now));
                        }
                    }
                }
                dirty |= browser.connection() != before || !answers.is_empty();
                for (id, answer) in answers {
                    updates.answer(id, answer);
                }
                if requests_closed && !browser.has_calls() { break; }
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
        connections.keep(|generation| browser.holds(generation));
        publish(updates, &mut published, browser.data())?;
    }
    if dirty {
        view::render(terminal, &browser, &mut view, settings, Instant::now())?;
    }
    Ok(())
}

/// The connections the Tick holds to the browsers' hosts and to the Daemon, each by a number of its
/// own.
struct Connections {
    last: u64,
    inbound: mpsc::Sender<(u64, Option<Vec<u8>>)>,
    /// The tasks that read them, so that one the Tick lets go is closed.
    readers: HashMap<u64, tokio::task::AbortHandle>,
}

impl Connections {
    fn new(inbound: mpsc::Sender<(u64, Option<Vec<u8>>)>) -> Self {
        Self {
            last: 0,
            inbound,
            readers: HashMap::new(),
        }
    }

    /// Reads and writes `stream` from now on: its number, and where to send what is to be written.
    fn add(&mut self, stream: UnixStream) -> (u64, mpsc::UnboundedSender<Vec<u8>>) {
        self.last += 1;
        let (read_half, write_half) = stream.into_split();
        let (outbound, queued) = mpsc::unbounded_channel();
        tokio::spawn(write_host(write_half, queued));
        let reader = tokio::spawn(read_host(self.last, read_half, self.inbound.clone()));
        self.readers.insert(self.last, reader.abort_handle());
        (self.last, outbound)
    }

    /// Closes the reading side too of those that are not `held` any more, as after a refusal.
    fn keep(&mut self, is_held: impl Fn(u64) -> bool) {
        self.readers.retain(|&generation, reader| {
            let is_held = is_held(generation);
            if !is_held {
                reader.abort();
            }
            is_held
        });
    }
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

/// Publishes `data`, the Tick's state, and keeps it in `published`, the state last published. The
/// state is bounded, but should it still be too large to send, the connection alone goes out
/// instead, so nothing the extension sends can end the Tick.
fn publish(updates: &mut TickStream, published: &mut Value, data: Value) -> Result<()> {
    if data == *published {
        return Ok(());
    }
    *published = if send_state(updates, published, &data).is_ok() {
        data
    } else {
        let short = json!({
            "connection": data["connection"],
            "error": "the Tick's state is too large to report",
        });
        send_state(updates, published, &short)?;
        short
    };
    Ok(())
}

fn send_state(updates: &mut TickStream, published: &Value, data: &Value) -> std::io::Result<()> {
    if is_quiet(published, data) {
        updates.replace_state(data.clone())
    } else {
        updates.publish(data.clone())
    }
}

/// Whether `data` differs from the state `published` only in what the Agent did itself or need not
/// wake for, such as the tabs. Every other change reaches an Agent that waits for the Tick.
fn is_quiet(published: &Value, data: &Value) -> bool {
    const WAKING: [&str; 5] = [
        "connection",
        "browser",
        "extension_outdated",
        "different_accounts",
        "last_event",
    ];
    fn steps(state: &Value) -> &[Value] {
        state["pending"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
    let (before, now) = (steps(published), steps(data));
    data["connection"] == Connection::CONNECTED
        && WAKING.iter().all(|&key| data[key] == published[key])
        && before.iter().all(|step| now.contains(step))
        // Adding a user step is the Agent's own call. Older extensions can also add approvals.
        && now
            .iter()
            .all(|step| step["kind"] == "user_step" || before.contains(step))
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
        KeyCode::Char('s') if !view.help => browser.stop(now),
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
        opened_with(Vec::new(), LastBrowser::default())
    }

    /// A Tick that opened with the native messaging host registered as `registration` says, and with
    /// `last` as the user's choice of before.
    fn opened_with(
        registration: Vec<registration::Entry>,
        last: LastBrowser,
    ) -> (Browser, Catalog) {
        let catalog = Catalog::default();
        let browser = Browser::new(
            catalog.clone(),
            Setup {
                session: Session::new(Some(SESSION), Some(Path::new("/work/ticks")), 1),
                socket_directory: PathBuf::from("/tmp/tick-browser-501"),
                registration: Ok(registration),
            },
            last,
        );
        (browser, catalog)
    }

    /// What the host of the browser `id` says of it; its user named it as its id.
    fn at(computer: &str, id: &str) -> Identity {
        Identity {
            id: id.to_owned(),
            computer: Some(computer.to_owned()),
            is_remote: computer != "mini",
        }
    }

    fn who(id: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "type": "browser", "id": id, "name": id, "product": "Chrome", "computer": "mini",
            "extension_version": EXTENSION_VERSION,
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
        browser.link(Way::Local(slot), generation, outbound);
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
                files: None,
            })
            .collect();
        serde_json::to_vec(&json!({
            "type": "hello",
            "extension_version": EXTENSION_VERSION,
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

    /// The `open` a browser on another computer gets.
    fn open_afar() -> Value {
        let mut open = open();
        open["transfers"] = json!(true);
        open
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
        assert_eq!(data["extension_version"], EXTENSION_VERSION);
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
            browser.unreachable(&Way::Local(slot), Unreachable::Absent, now);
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
        assert_eq!(
            LastBrowser::load(Some(root.path())).browser(),
            Some(&at("mini", "home"))
        );
        assert!(browser.call(request(4, BROWSERS_TOOL), now).is_none());
        let answers = browser.list_unreachable(&Unreachable::Absent, now);
        assert_eq!(answers[0].0, json!(4));
        assert_eq!(
            answers[0].1.clone().unwrap()["browsers"][1],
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
        last.choose(&at("mini", "home")).unwrap();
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
        assert!(data["hint"].as_str().unwrap().contains("in a moment"));
        assert!(data.get("long_wait").is_none());
        assert!(!catalog.serves_extension());
        // The Agent waits for a moment, then turns to the user.
        assert_eq!(browser.next_deadline(), Some(now + LOST_WAIT));
        browser.expire(now + LOST_WAIT);
        let data = browser.data();
        assert_eq!(data["long_wait"], true);
        assert!(data["hint"].as_str().unwrap().contains("Tell the user"));
        assert_eq!(browser.next_deadline(), None);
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

    /// What the host of a copy of the profile `work` says, whose user named it `name`.
    fn copy_of_work(name: &str) -> Vec<u8> {
        let mut copy: Value = serde_json::from_slice(&who("work")).unwrap();
        copy["name"] = json!(name);
        encoded(&copy)
    }

    #[test]
    fn a_copy_on_this_computer_connected_beside_the_browser_in_use_never_takes_its_place() {
        let now = Instant::now();
        let later = now + LOST_WAIT;
        for is_copy_reopened in [false, true] {
            let (mut browser, _, _queued) = connected();
            let (outbound, mut copy) = mpsc::unbounded_channel();
            browser.link(Way::Local(2), 2, outbound);
            browser.receive(2, &copy_of_work("B"), now);
            assert!(browser.is_connected());
            if is_copy_reopened {
                browser.unlink(2, now);
            }
            browser.unlink(1, now);
            if is_copy_reopened {
                let (outbound, reopened) = mpsc::unbounded_channel();
                browser.link(Way::Local(1), 3, outbound);
                browser.receive(3, &copy_of_work("B"), now);
                copy = reopened;
            }
            browser.expire(later);
            assert!(sent(&mut copy).is_empty());
            let data = browser.data();
            assert_eq!(data["connection"], "lost");
            assert_eq!(data["browser"]["label"], "mini · Chrome · work");
            assert_eq!(data["browsers"][0]["label"], "mini · Chrome · B");
            assert!(data["hint"].as_str().unwrap().contains("choose again"));
            // The user's word moves the Tick on.
            let choice = use_remote(1, "work", "mini · Chrome · B");
            assert!(browser.call(choice, later).is_none());
            assert_eq!(sent(&mut copy), [open()]);
        }
    }

    #[test]
    fn a_refusal_of_the_browser_in_use_does_not_lead_into_its_copy() {
        let now = Instant::now();
        let (mut browser, _, _queued) = connected();
        let (outbound, mut copy) = mpsc::unbounded_channel();
        browser.link(Way::Local(2), 2, outbound);
        browser.receive(2, &copy_of_work("B"), now);
        let refused = json!({"type": "refused", "protocol": 2, "code": "session", "message": "already connected"});
        browser.receive(1, &encoded(&refused), now);
        browser.expire(now + REFUSED_RETRY);
        assert!(sent(&mut copy).is_empty());
        let data = browser.data();
        assert_eq!(data["connection"], "refused");
        assert_eq!(data["browsers"][0]["label"], "mini · Chrome · B");
        assert!(data["hint"].as_str().unwrap().contains("choose again"));
    }

    #[test]
    fn of_two_copies_on_this_computer_none_is_taken_or_chosen_by_guess() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        // The one chosen last was one of them, and the Tick meets both at once.
        let mut queues = Vec::new();
        for slot in [1, 2] {
            let (outbound, queued) = mpsc::unbounded_channel();
            browser.link(Way::Local(slot), slot as u64, outbound);
            browser.receive(slot as u64, &copy_of_work("work"), now);
            queues.push(queued);
        }
        // Without a file to write it to, the choice holds for this Tick.
        assert!(browser.last.choose(&at("mini", "work")).is_err());
        browser.expire(now + SETTLE_TIME);
        assert_eq!(browser.data()["connection"], "choose");
        let label = browser.browsers()[0].label.clone();
        assert_eq!(browser.browsers()[1].label, label);
        let (_, unclear) = browser.call(use_remote(1, "work", &label), now).unwrap();
        let error = unclear.unwrap_err();
        assert_eq!(error.data, Some(json!({"code": "label_ambiguous"})));
        assert!(queues.iter_mut().all(|queued| sent(queued).is_empty()));
        // Once the user named one of them it can be chosen.
        browser.receive(2, &copy_of_work("B"), now);
        let choice = use_remote(2, "work", "mini · Chrome · B");
        assert!(browser.call(choice, now).is_none());
        assert_eq!(sent(&mut queues[1]), [open()]);
        assert!(sent(&mut queues[0]).is_empty());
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
    fn silent_hosts_release_other_browsers_and_retry_with_a_growing_pause() {
        let (mut browser, _) = browser();
        let (outbound, _silent) = mpsc::unbounded_channel();
        browser.link(Way::Local(1), 1, outbound);
        let now = Instant::now();
        let mut work = connect(&mut browser, 2, 2, "work", now);
        browser.expire(now + SETTLE_TIME);
        assert!(sent(&mut work).is_empty());
        let due = browser.next_deadline().unwrap();
        assert!(due <= now + OPEN_TIMEOUT);
        browser.expire(due);
        assert!(!browser.holds(1));
        assert_eq!(sent(&mut work), [open()]);
        assert!(!browser.look(due).contains(&1));
        assert!(browser.look(due + remote::FIRST_PAUSE).contains(&1));
        let (outbound, _again) = mpsc::unbounded_channel();
        browser.link(Way::Local(1), 3, outbound);
        browser.receive(2, &hello(&[("read_page", false)]), due);
        let next = browser.next_deadline().unwrap();
        browser.expire(next);
        assert!(!browser.holds(3));
        assert!(!browser.look(next + remote::FIRST_PAUSE).contains(&1));
        assert!(browser.look(next + remote::FIRST_PAUSE * 2).contains(&1));
        assert!(browser.is_connected());
    }

    #[test]
    fn a_silent_daemon_does_not_hold_a_choice_or_replay_a_call() {
        let (mut browser, mut queued) = connected_afar();
        let now = Instant::now();
        browser.call(request(1, "computer"), now);
        assert_eq!(sent(&mut queued).len(), 1);
        assert_eq!(browser.unlink(1, now).len(), 1);
        let later = now + LOOK_INTERVAL;
        browser.look(later);
        assert!(
            browser
                .look_afar(later)
                .contains(&Target::Browser("desk".into()))
        );
        let (outbound, mut silent) = mpsc::unbounded_channel();
        browser.link(Way::Remote("desk".into()), 2, outbound);
        let due = browser.next_deadline().unwrap();
        assert!(browser.expire(due).is_empty());
        assert_eq!(sent(&mut silent), [json!({"type":"browser","id":"desk"})]);
        assert!(!browser.holds(2));
        let mut work = connect(&mut browser, 1, 3, "work", due);
        assert!(browser.call(choose(2, "work"), due).is_none());
        assert_eq!(sent(&mut work), [open()]);
        browser.receive(3, &hello(&[("computer", true)]), due);
        assert!(sent(&mut work).is_empty());
    }

    #[test]
    fn a_silent_hello_on_an_automatic_choice_gets_a_fresh_connection() {
        let (mut browser, _) = browser();
        let mut first = opening(&mut browser, 1);
        assert_eq!(sent(&mut first), [open()]);
        let due = browser.next_deadline().unwrap();
        browser.expire(due);
        assert!(!browser.holds(1));
        let retry = due + remote::FIRST_PAUSE;
        assert!(browser.look(retry).contains(&1));
        let mut second = connect(&mut browser, 1, 2, "work", retry);
        browser.expire(retry + SETTLE_TIME);
        assert_eq!(sent(&mut second), [open()]);
    }

    #[test]
    fn a_choice_whose_session_does_not_open_is_answered_with_the_reason() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        let root = tempfile::tempdir().unwrap();
        browser.last = LastBrowser::load(Some(root.path()));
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
        assert_eq!(
            LastBrowser::load(Some(root.path())).browser().unwrap().id,
            "work"
        );
        let message = &answers[0].1.as_ref().unwrap_err().message;
        assert!(message.contains("choice was saved") && message.contains("connection"));

        assert!(!browser.holds(1));
        let now = now + OPEN_TIMEOUT + remote::FIRST_PAUSE;
        assert!(browser.look(now).contains(&1));
        let mut retry = connect(&mut browser, 1, 2, "work", now);
        assert_eq!(sent(&mut retry), [open()]);
        assert!(browser.call(choose(2, "work"), now).is_none());
        let answers = browser.receive(
            2,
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
                &json!({"type": "browser", "id": id, "product": "Chrome", "extension_version": EXTENSION_VERSION}),
            )
            .unwrap()
        };
        let mut connections = Vec::new();
        for (slot, id) in [(1, "aaaa-1111"), (2, "bbbb-2222")] {
            let (outbound, queued) = mpsc::unbounded_channel();
            browser.link(Way::Local(slot), slot as u64, outbound);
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
        browser.unreachable(
            &Way::Local(1),
            Unreachable::Refused("reload the extension".into()),
            now,
        );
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
        browser.unreachable(&Way::Local(1), Unreachable::Absent, now);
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
        for part in [
            "0.1.0",
            EXTENSION_VERSION,
            "chrome://extensions",
            "approval in the browser",
        ] {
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
    fn missing_receipts_are_unknown_even_for_tools_without_approval() {
        let (mut browser, _queued) = connected_afar();
        let now = Instant::now();
        browser.receive(
            1,
            &hello(&[("tabs_close", false), ("leave_to_user", false)]),
            now,
        );
        assert!(browser.call(request(10, "tabs_close"), now).is_none());
        assert!(browser.call(request(11, "leave_to_user"), now).is_none());
        let result = encoded(&json!({"type":"result","id":1,"ok":false,
            "error":{"code":"outcome_unknown","message":"The receipt was lost."}}));
        let answers = browser.receive(1, &result, now);
        assert_eq!(code(&answers[0]), "outcome_unknown");
        let error = answers[0].1.as_ref().unwrap_err();
        assert!(error.message.contains("The receipt was lost."));
        assert!(error.message.contains("tabs"));
        let answers = browser.unlink(1, now);
        assert_eq!(code(&answers[0]), "outcome_unknown");
        assert!(
            answers[0]
                .1
                .as_ref()
                .unwrap_err()
                .message
                .contains("pending")
        );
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
        assert_eq!(error.data, Some(json!({"code": "outcome_unknown"})));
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
            error.message.contains("Whether it took effect is unknown"),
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
        assert_eq!(codes, [json!("outcome_unknown"), json!("outcome_unknown")]);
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
        browser.unreachable(&Way::Local(1), Unreachable::Absent, now);
        assert_eq!(browser.data()["connection"], "lost");
    }

    #[test]
    fn a_title_during_identification_first_travels_with_open() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        hear_list(&mut browser, &list(&[desk()]), now);
        browser.expire(now + SETTLE_TIME);
        let (outbound, mut queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("desk".into()), 1, outbound);
        browser.chat(ChatNews {
            title: Some("New title".into()),
            awaits_approval: true,
        });
        assert_eq!(sent(&mut queued), [json!({"type":"browser","id":"desk"})]);
        let mut who = desk();
        who["type"] = json!("browser");
        browser.receive(1, &encoded(&who), now);
        let mut expected = open_afar();
        expected["chat_title"] = json!("New title");
        assert_eq!(sent(&mut queued), [expected]);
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
        let now = Instant::now();
        browser.stop(now);
        assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
        // It is said for a moment, also while the session goes on.
        assert_eq!(browser.notice(now), Some(Notice::StopSent));
        assert_eq!(browser.next_redraw(now), Some(now + NOTICE_TIME));
        assert!(browser.is_connected());
        assert_eq!(browser.notice(now + NOTICE_TIME), None);
        browser.unlink(1, now);
        browser.stop(now + NOTICE_TIME);
        assert_eq!(browser.notice(now + NOTICE_TIME), None);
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
        browser.stop(later);
        assert_eq!(browser.mark(4, later), None);
        // Nothing is left to draw but the end of the notice.
        assert_eq!(browser.next_redraw(later), Some(later + NOTICE_TIME));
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
            told_rows: None,
            tab_rows: vec![(1, 4), (2, 7)],
        };
        let now = Instant::now();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            press(&mut view, &mut browser, &key(KeyCode::Char('s')), now),
            None
        );
        assert_eq!(browser.notice(now), Some(Notice::StopSent));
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

    /// What the Tick published of `states`, one after the other: the updates it sent and the state a
    /// read then has.
    fn updates_of(states: &[Value]) -> (Vec<Value>, Value) {
        let mut stream = TickStream::in_memory(Catalog::default());
        let mut published = Value::Null;
        for state in states {
            publish(&mut stream, &mut published, state.clone()).unwrap();
        }
        (stream.records().all(), published)
    }

    #[test]
    fn what_the_agent_did_itself_is_published_without_an_update_and_leaves_no_gap() {
        let (mut browser, _, _queued) = connected();
        let now = Instant::now();
        let step = json!({"id": "s1", "kind": "user_step", "summary": "Pay", "tab_id": 4});
        let mut states = vec![browser.data()];
        for state in [
            json!({"tabs": [home_tab("Checkout")]}),
            json!({"tabs": [home_tab("Checkout")], "label": "Shop", "group_color": "green"}),
            json!({"tabs": [home_tab("Checkout")], "pending": [step]}),
        ] {
            browser.receive(1, &encoded(&json!({"type": "update", "state": state})), now);
            states.push(browser.data());
        }
        let (updates, read) = updates_of(&states);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(read["pending"], json!([step]));

        // The user acted: the next update follows the first one.
        let acted = json!({"type": "update", "state": {
            "tabs": [home_tab("Paid")], "pending": [step], "last_event": "At 14:03:22 the user acted in tab 4",
        }});
        browser.receive(1, &encoded(&acted), now);
        states.push(browser.data());
        let (updates, read) = updates_of(&states);
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert_eq!(updates[1]["seq"], 2);
        assert_eq!(updates[1]["data"], read);
    }

    #[test]
    fn what_the_agent_has_to_hear_of_sends_an_update() {
        let connected = json!({
            "connection": "connected", "browser": {"id": "work", "label": "Work"}, "tabs": [],
            "pending": [{"id": "s1", "kind": "user_step", "summary": "Pay"}],
        });
        for (key, value) in [
            ("connection", json!("lost")),
            ("browser", json!({"id": "home", "label": "Home"})),
            ("extension_outdated", json!("It is outdated.")),
            (
                "different_accounts",
                json!("They are signed in to two accounts."),
            ),
            ("last_event", json!("At 14:03:22 the user closed tab 4")),
            ("pending", json!([])),
            (
                "pending",
                json!([{"id": "s1", "kind": "user_step", "summary": "Pay the rest"}]),
            ),
            (
                "pending",
                json!([{"id": "s1", "kind": "user_step", "summary": "Pay"}, {"id": "a1", "kind": "approval", "summary": "Click"}]),
            ),
        ] {
            let mut changed = connected.clone();
            changed[key] = value;
            // Both ways: what the state no longer says is news too.
            for states in [
                [connected.clone(), changed.clone()],
                [changed.clone(), connected.clone()],
            ] {
                let is_step_added = key == "pending" && states[0]["pending"] == json!([]);
                let (updates, _) = updates_of(&states);
                assert_eq!(
                    updates.len(),
                    if is_step_added { 1 } else { 2 },
                    "{states:?}"
                );
            }
        }
    }

    #[test]
    fn a_state_too_large_to_send_is_published_as_the_connection_alone() {
        let large = json!({
            "connection": "connected",
            "tabs": ["x".repeat(tick_protocol::MAX_UPDATE_BYTES)],
        });
        let (updates, read) = updates_of(&[large.clone(), large]);
        assert_eq!(updates.len(), 1);
        assert_eq!(read["connection"], "connected");
        assert!(read["error"].as_str().unwrap().contains("too large"));
        assert_eq!(updates[0]["data"], read);
    }

    /// The connection that lists the browsers on other computers.
    const LIST: u64 = 100;

    fn encoded(message: &Value) -> Vec<u8> {
        serde_json::to_vec(message).unwrap()
    }

    /// The browser `id` of a profile called `name` on `computer`, as the Daemon lists it.
    fn listed(id: &str, computer: &str, name: &str) -> Value {
        json!({"id": id, "name": name, "product": "Chrome", "computer": computer, "extension_version": EXTENSION_VERSION})
    }

    /// A browser on the computer `studio`, called `studio · Chrome · desk`.
    fn desk() -> Value {
        listed("desk", "studio", "desk")
    }

    fn list(browsers: &[Value]) -> Vec<u8> {
        encoded(&json!({
            "type": "browsers", "account": {"id": "u_1", "name": "Ada"}, "browsers": browsers,
        }))
    }

    fn absent(reason: &str) -> Vec<u8> {
        encoded(&json!({"type": "browsers", "reason": reason, "browsers": []}))
    }

    /// Connects the list and hears `message` on it.
    fn hear_list(browser: &mut Browser, message: &[u8], now: Instant) -> Vec<Answer> {
        browser.link_list(LIST, mpsc::unbounded_channel().0);
        browser.receive(LIST, message, now)
    }

    /// Connects to the browser `id` at the Daemon, which the Tick asks for at `now`, as the
    /// connection `generation`. The Daemon says who it is at once.
    fn reach(
        browser: &mut Browser,
        generation: u64,
        id: &str,
        now: Instant,
    ) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let targets = browser.look_afar(now);
        assert!(
            targets.contains(&Target::Browser(id.to_owned())),
            "{targets:?}"
        );
        let mut listed = browser.remote.browsers().iter();
        let mut who = json!(listed.find(|listed| listed.id == id).unwrap());
        who["type"] = json!("browser");
        let (outbound, mut queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote(id.to_owned()), generation, outbound);
        assert_eq!(sent(&mut queued), [json!({"type": "browser", "id": id})]);
        browser.receive(generation, &encoded(&who), now);
        queued
    }

    /// A Tick with its session open in `desk`, the only browser there is, on the connection 1.
    fn connected_afar() -> (Browser, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (mut browser, _) = browser();
        let now = Instant::now();
        hear_list(&mut browser, &list(&[desk()]), now);
        browser.expire(now + SETTLE_TIME);
        let mut queued = reach(&mut browser, 1, "desk", now);
        assert_eq!(sent(&mut queued), [open_afar()]);
        browser.receive(1, &hello(&[("read_page", false), ("computer", true)]), now);
        assert!(browser.is_connected() && browser.is_remote());
        (browser, queued)
    }

    /// The ids of the browsers there are, each with whether it is on another computer.
    fn ids(browser: &Browser) -> Vec<(String, bool)> {
        browser
            .browsers()
            .into_iter()
            .map(|one| (one.id, one.other_computer))
            .collect()
    }

    fn use_remote(id: u64, browser: &str, label: &str) -> ToolRequest {
        ToolRequest {
            args: json!({"browser": browser, "label": label}),
            ..choose(id, browser)
        }
    }

    fn ask_for_others(id: u64) -> ToolRequest {
        ToolRequest {
            args: json!({"other_computers": true}),
            ..request(id, BROWSERS_TOOL)
        }
    }

    fn code(answer: &Answer) -> Value {
        answer.1.clone().unwrap_err().data.unwrap()["code"].clone()
    }

    #[test]
    fn the_browsers_on_other_computers_are_asked_for_only_while_they_matter() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        // None on this computer serves.
        assert_eq!(browser.look_afar(now), [Target::List]);
        hear_list(&mut browser, &list(&[]), now);
        assert!(browser.look_afar(now).is_empty());
        assert!(browser.holds(LIST));
        // One does: the list is let go and not asked for again.
        let _work = opening(&mut browser, 1);
        browser.receive(1, &hello(&[("read_page", false)]), now);
        assert!(browser.look_afar(now).is_empty());
        assert!(!browser.holds(LIST));
        assert!(
            browser
                .look_afar(now + Duration::from_secs(3600))
                .is_empty()
        );

        // The Agent asks: there is one list connection for a while.
        assert!(browser.call(request(1, BROWSERS_TOOL), now).is_none());
        assert!(browser.has_calls());
        assert_eq!(browser.look_afar(now), [Target::List]);
        let answers = hear_list(&mut browser, &list(&[desk()]), now);
        let answer = answers[0].1.clone().unwrap();
        assert_eq!(
            answer["browsers"],
            json!([
                {"id": "work", "label": "mini · Chrome · work", "in_use": true, "last_chosen": false},
                {"id": "desk", "label": "studio · Chrome · desk", "in_use": false, "last_chosen": false, "other_computer": true},
            ])
        );
        assert!(answer.get("other_computers").is_none());
        // While it is open the answer comes at once.
        assert!(browser.call(request(2, BROWSERS_TOOL), now).is_some());
        assert!(browser.look_afar(now + Duration::from_secs(300)).is_empty());
        assert!(browser.holds(LIST));
        browser.look_afar(now + Duration::from_secs(601));
        assert!(!browser.holds(LIST));
        assert!(browser.is_connected());
    }

    #[test]
    fn a_browser_reached_both_ways_is_there_once_and_only_the_user_changes_the_way() {
        let now = Instant::now();
        let later = now + LOST_WAIT;
        let here = || list(&[listed("work", "mini", "work"), desk()]);
        // On this computer first. The user stops the Agent while nothing runs.
        let (mut browser, _, mut queued) = connected();
        hear_list(&mut browser, &here(), now);
        assert_eq!(
            ids(&browser),
            [("work".to_owned(), false), ("desk".to_owned(), true)]
        );
        assert!(!browser.is_remote());
        browser.stop(now);
        assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
        browser.unlink(1, now);
        browser.expire(later);
        // The Daemon has it, where the stop and the tabs of the session are not known.
        assert!(browser.look_afar(later).is_empty());
        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(data["browser"]["id"], "work");
        assert_eq!(data["browsers"][0]["label"], "mini · Chrome · work");
        assert_eq!(data["browsers"][0]["other_computer"], true);
        assert!(data["hint"].as_str().unwrap().contains("another way"));
        let chosen = use_remote(1, "work", "mini · Chrome · work");
        assert!(browser.call(chosen, later).is_none());
        let mut afar = reach(&mut browser, 2, "work", later);
        assert_eq!(sent(&mut afar), [open_afar()]);

        // Without a new choice the session goes on once its own host is back.
        let (mut browser, _, _queued) = connected();
        hear_list(&mut browser, &here(), now);
        browser.unlink(1, now);
        browser.expire(later);
        let mut again = connect(&mut browser, 1, 2, "work", later);
        assert_eq!(sent(&mut again), [open()]);

        // Listed by the Daemon first, and the only one.
        let started = || {
            let (mut browser, _) = self::browser();
            hear_list(&mut browser, &list(&[listed("work", "mini", "work")]), now);
            browser.expire(now + SETTLE_TIME);
            let mut afar = reach(&mut browser, 1, "work", now);
            assert_eq!(sent(&mut afar), [open_afar()]);
            browser.receive(1, &hello(&[("read_page", false)]), now);
            let mut local = connect(&mut browser, 1, 2, "work", now);
            assert_eq!(ids(&browser), [("work".to_owned(), true)]);
            assert!(browser.is_remote() && sent(&mut local).is_empty());
            browser.stop(now);
            assert_eq!(sent(&mut afar), [json!({"type": "stop"})]);
            browser.unlink(1, now);
            browser.receive(LIST, &list(&[]), now);
            browser.look(later);
            browser.expire(later);
            assert!(browser.look_afar(later).is_empty());
            assert!(sent(&mut local).is_empty());
            (browser, local)
        };
        let (mut browser, mut local) = started();
        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(data["browser"]["other_computer"], true);
        assert_eq!(
            data["browsers"],
            json!([{"id": "work", "label": "mini · Chrome · work", "in_use": false, "last_chosen": false}])
        );
        assert!(data["hint"].as_str().unwrap().contains("another way"));
        assert!(browser.call(choose(1, "work"), later).is_none());
        assert_eq!(sent(&mut local), [open()]);
        assert!(!browser.is_remote());

        let (mut browser, mut local) = started();
        browser.receive(LIST, &list(&[listed("work", "mini", "work")]), later);
        let mut again = reach(&mut browser, 3, "work", later);
        assert_eq!(sent(&mut again), [open_afar()]);
        assert!(sent(&mut local).is_empty());
    }

    #[test]
    fn a_copy_of_the_browser_on_another_computer_neither_hides_nor_takes_over_the_session() {
        let now = Instant::now();
        let (mut browser, _, _queued) = connected();
        // The account lists the copy, which took the place of the one here.
        let copy = list(&[listed("work", "studio", "work")]);
        hear_list(&mut browser, &copy, now);
        let data = json!(browser.browsers());
        assert_eq!(
            data,
            json!([
                {"id": "work", "label": "mini · Chrome · work", "in_use": true, "last_chosen": false},
                {"id": "work", "label": "studio · Chrome · work", "in_use": false, "last_chosen": false, "other_computer": true},
            ])
        );

        // The one here goes for long: the copy is another browser, and the Tick waits.
        browser.unlink(1, now);
        browser.expire(now + LOST_WAIT);
        assert!(browser.look_afar(now + LOST_WAIT).is_empty());
        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(data["browser"]["label"], "mini · Chrome · work");
        assert_eq!(data["browsers"][0]["label"], "studio · Chrome · work");
        // It is here again.
        let mut again = connect(&mut browser, 1, 2, "work", now + LOST_WAIT);
        assert_eq!(sent(&mut again), [open()]);
    }

    #[test]
    fn of_two_copies_with_one_id_the_label_says_which_is_meant() {
        let now = Instant::now();
        let (mut browser, catalog, mut queued) = connected();
        let here = catalog.descriptor();
        hear_list(
            &mut browser,
            &list(&[listed("work", "studio", "work")]),
            now,
        );
        // The Agent asked, so the list is kept.
        assert!(browser.call(request(9, BROWSERS_TOOL), now).is_some());
        for tool in [USE_BROWSER_TOOL, SHOW_BROWSER_TOOL] {
            let unclear = ToolRequest {
                args: json!({"browser": "work"}),
                ..request(1, tool)
            };
            let (_, refused) = browser.call(unclear, now).unwrap();
            let error = refused.unwrap_err();
            assert_eq!(error.data, Some(json!({"code": "label_needed"})), "{tool}");
            for label in ["mini · Chrome · work", "studio · Chrome · work"] {
                assert!(error.message.contains(label), "{tool}: {}", error.message);
            }
        }
        assert!(sent(&mut queued).is_empty() && browser.look_afar(now).is_empty());

        let chosen = use_remote(2, "work", "studio · Chrome · work");
        assert!(browser.call(chosen, now).is_none());
        let mut copy = reach(&mut browser, 2, "work", now);
        assert_eq!(sent(&mut copy), [open_afar()]);
        browser.receive(2, &hello(&[("read_page", false), ("computer", true)]), now);
        assert!(browser.is_connected() && browser.is_remote());
        // A call allowed for the one here is stale in the copy.
        assert_eq!(catalog.descriptor().tools, here.tools);
        assert_ne!(catalog.descriptor().revision, here.revision);
        // The one here serves on, and is not taken when the copy goes.
        let mut work = connect(&mut browser, 1, 3, "work", now);
        browser.unlink(2, now);
        browser.receive(LIST, &list(&[]), now);
        browser.expire(now + LOST_WAIT);
        assert_eq!(browser.connection(), Connection::Lost);
        assert!(sent(&mut work).is_empty());
    }

    #[test]
    fn a_listed_browser_whose_computer_is_not_named_is_another_one_the_user_has_to_choose() {
        let now = Instant::now();
        let mut unnamed = listed("work", "mini", "work");
        unnamed.as_object_mut().unwrap().remove("computer");
        let unnamed_list = list(std::slice::from_ref(&unnamed));
        let (mut browser, _, _queued) = connected();
        hear_list(&mut browser, &unnamed_list, now);
        assert_eq!(
            ids(&browser),
            [("work".to_owned(), false), ("work".to_owned(), true)]
        );
        // The one here goes, and the session does not go on there.
        browser.unlink(1, now);
        browser.expire(now + LOST_WAIT);
        assert!(browser.look_afar(now + LOST_WAIT).is_empty());
        assert_eq!(browser.connection(), Connection::Lost);

        // The user chooses it; after it went away they have to again.
        let label = "another computer · Chrome · work";
        assert!(browser.call(use_remote(1, "work", label), now).is_none());
        let mut afar = reach(&mut browser, 2, "work", now);
        assert_eq!(sent(&mut afar), [open_afar()]);
        browser.receive(2, &hello(&[("read_page", false)]), now);
        // What the Daemon says of it again ends nothing.
        let mut same = unnamed.clone();
        same["type"] = json!("browser");
        browser.receive(2, &encoded(&same), now);
        assert!(browser.is_connected());
        browser.unlink(2, now);
        browser.receive(LIST, &list(&[]), now);
        browser.receive(LIST, &unnamed_list, now);
        browser.expire(now + LOST_WAIT);
        assert!(browser.look_afar(now + LOST_WAIT).is_empty());
        assert_eq!(browser.data()["browsers"][0]["label"], label);

        // Nor does a Tick that used none yet take it by itself.
        let (mut fresh, _) = self::browser();
        hear_list(&mut fresh, &unnamed_list, now);
        fresh.expire(now + SETTLE_TIME);
        assert_eq!(fresh.data()["connection"], "choose");
        assert!(!fresh.data()["hint"].as_str().unwrap().contains("Several"));
        assert!(
            browser.data()["hint"]
                .as_str()
                .unwrap()
                .contains("choose again")
        );
    }

    /// A Tick whose user chose `desk` while its computer had no name, with the connection 1 to it
    /// made and not answered yet.
    fn chose_unnamed_desk(now: Instant) -> (Browser, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (mut browser, _) = browser();
        hear_list(&mut browser, &list(&[unnamed_desk()]), now);
        let choice = use_remote(1, "desk", UNNAMED_DESK);
        assert!(browser.call(choice, now).is_none());
        let queued = reach(&mut browser, 1, "desk", now);
        (browser, queued)
    }

    const UNNAMED_DESK: &str = "another computer · Chrome · desk";

    fn unnamed_desk() -> Value {
        let mut unnamed = desk();
        unnamed.as_object_mut().unwrap().remove("computer");
        unnamed
    }

    /// What the Daemon says on the connection to `listed`.
    fn said(listed: &Value) -> Vec<u8> {
        let mut who = listed.clone();
        who["type"] = json!("browser");
        encoded(&who)
    }

    /// Asserts that the Tick lost the unnamed `desk` and leaves the named one to the user, who can
    /// choose it.
    fn assert_named_desk_waits_for_the_user(browser: &mut Browser, now: Instant) {
        let later = now + REFUSED_RETRY + LOST_WAIT;
        browser.look(later);
        browser.expire(later);
        assert!(browser.look_afar(later).is_empty());
        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(data["browser"]["label"], UNNAMED_DESK);
        assert_eq!(data["browsers"][0]["label"], "studio · Chrome · desk");
        assert!(data["hint"].as_str().unwrap().contains("choose again"));
        let choice = use_remote(9, "desk", "studio · Chrome · desk");
        assert!(browser.call(choice, later).is_none());
        let mut named = reach(browser, 9, "desk", later);
        assert_eq!(sent(&mut named), [open_afar()]);
    }

    #[test]
    fn a_name_that_comes_while_the_session_is_open_is_another_browser() {
        let now = Instant::now();
        let (mut browser, mut queued) = chose_unnamed_desk(now);
        browser.receive(1, &hello(&[("computer", true)]), now);
        assert!(browser.is_connected());
        sent(&mut queued);
        // As the Daemon tells it: on the connection first, then in the list, then the refusal.
        browser.receive(1, &said(&desk()), now);
        assert!(!browser.holds(1));
        browser.receive(LIST, &list(&[desk()]), now);
        let refused = json!({"type": "refused", "protocol": 2, "code": "not_linked", "message": "not connected"});
        assert!(browser.receive(1, &encoded(&refused), now).is_empty());
        assert!(sent(&mut queued).is_empty());
        assert_named_desk_waits_for_the_user(&mut browser, now);

        // The same after a loss in which the name came.
        let (mut browser, _queued) = chose_unnamed_desk(now);
        browser.receive(1, &hello(&[("computer", true)]), now);
        browser.unlink(1, now);
        browser.receive(LIST, &list(&[]), now);
        browser.receive(LIST, &list(&[desk()]), now);
        assert_named_desk_waits_for_the_user(&mut browser, now);
    }

    #[test]
    fn a_name_that_comes_while_the_session_is_being_opened_is_another_browser() {
        let now = Instant::now();
        let (mut browser, mut queued) = chose_unnamed_desk(now);
        assert_eq!(sent(&mut queued), [open_afar()]);
        let answers = browser.receive(1, &said(&desk()), now);
        assert_eq!(code(&answers[0]), "disconnected");
        assert!(
            browser
                .receive(1, &hello(&[("computer", true)]), now)
                .is_empty()
        );
        assert!(!browser.is_connected());
        // Its tools are not offered, and no call reaches it.
        let refused = browser.call(request(2, "computer"), now).unwrap().1;
        assert!(refused.is_err());
        assert!(sent(&mut queued).is_empty());
        browser.receive(LIST, &list(&[desk()]), now);
        assert_named_desk_waits_for_the_user(&mut browser, now);
    }

    #[test]
    fn the_first_answer_must_match_even_an_unnamed_computer() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        let mut unnamed = desk();
        unnamed.as_object_mut().unwrap().remove("computer");
        hear_list(&mut browser, &list(&[unnamed]), now);
        let choice = use_remote(1, "desk", "another computer · Chrome · desk");
        assert!(browser.call(choice, now).is_none());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("desk".into()), 1, outbound);
        browser.receive(LIST, &list(&[desk()]), now);
        assert!(!browser.browsers()[0].in_use);
        assert_eq!(browser.label(), Some("another computer · Chrome · desk"));
        let mut copy = desk();
        copy["type"] = json!("browser");
        let answers = browser.receive(1, &encoded(&copy), now);
        assert_eq!(code(&answers[0]), "disconnected");
        assert_eq!(sent(&mut queued), [json!({"type":"browser","id":"desk"})]);
        browser.receive(LIST, &list(&[desk()]), now);
        assert!(browser.look_afar(now + LOST_WAIT).is_empty());
        assert_eq!(browser.connection(), Connection::Lost);
    }

    #[test]
    fn a_daemon_that_answers_for_a_copy_on_another_computer_gets_no_session() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        let studio = list(&[listed("work", "studio", "work")]);
        let mut laptop = listed("work", "laptop", "work");
        laptop["type"] = json!("browser");
        hear_list(&mut browser, &studio, now);
        let chosen = use_remote(1, "work", "studio · Chrome · work");
        assert!(browser.call(chosen, now).is_none());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("work".into()), 1, outbound);
        assert_eq!(
            sent(&mut queued),
            [json!({"type": "browser", "id": "work"})]
        );
        let answers = browser.receive(1, &encoded(&laptop), now);
        assert_eq!(code(&answers[0]), "disconnected");
        assert!(sent(&mut queued).is_empty() && !browser.holds(1));

        // So also when a copy takes the place of the one in use.
        for computer in [json!("laptop"), Value::Null] {
            let (mut browser, mut queued) = connected_afar();
            let mut copy = desk();
            copy["computer"] = computer;
            browser.receive(LIST, &list(std::slice::from_ref(&copy)), now);
            assert!(browser.is_connected());
            copy["type"] = json!("browser");
            browser.receive(1, &encoded(&copy), now);
            assert_eq!(browser.connection(), Connection::Lost);
            assert_eq!(browser.label(), Some("studio · Chrome · desk"));
            assert!(sent(&mut queued).is_empty() && !browser.holds(1));
            browser.look(now + REFUSED_RETRY);
            assert!(browser.look_afar(now + REFUSED_RETRY).is_empty());
        }

        // And a label is shown in no other browser than the one it is of.
        let (mut browser, _) = self::browser();
        hear_list(&mut browser, &studio, now);
        let show = ToolRequest {
            args: json!({"browser": "work", "label": "studio · Chrome · work"}),
            ..request(1, SHOW_BROWSER_TOOL)
        };
        assert!(browser.call(show, now).is_none());
        let (outbound, mut queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("work".into()), 1, outbound);
        let answers = browser.receive(1, &encoded(&laptop), now);
        assert_eq!(code(&answers[0]), "not_shown");
        assert_eq!(sent(&mut queued).len(), 1);
        assert!(!browser.holds(1) && !browser.has_calls());
    }

    #[test]
    fn a_copy_listed_before_the_connection_tells_is_not_taken_for_the_browser_in_use() {
        let now = Instant::now();
        let laptop = list(&[listed("desk", "laptop", "desk")]);
        let label = "laptop · Chrome · desk";

        // Its label is not shown in the browser that is still connected.
        let (mut browser, mut queued) = connected_afar();
        browser.receive(LIST, &laptop, now);
        assert!(browser.is_connected());
        assert!(browser.browsers().iter().all(|one| !one.in_use));
        let show = ToolRequest {
            args: json!({"browser": "desk", "label": label}),
            ..request(1, SHOW_BROWSER_TOOL)
        };
        let refused = browser.call(show, now).unwrap();
        assert_eq!(code(&refused), "not_shown");
        assert!(sent(&mut queued).is_empty());
        // Nothing is left to be shown once that one is gone, as the Agent was told.
        browser.unlink(1, now);
        assert!(browser.look_afar(now).is_empty());

        // Chosen, it gets a session of its own on a connection that says who it is.
        let (mut browser, mut queued) = connected_afar();
        browser.receive(LIST, &laptop, now);
        assert!(browser.call(use_remote(1, "desk", label), now).is_none());
        assert!(sent(&mut queued).is_empty() && !browser.holds(1));
        assert!(!browser.is_connected());
        let mut copy = reach(&mut browser, 2, "desk", now);
        assert_eq!(sent(&mut copy), [open_afar()]);
        browser.receive(2, &hello(&[("read_page", false)]), now);
        assert!(browser.is_connected());
        assert_eq!(browser.label(), Some(label));
    }

    #[test]
    fn a_name_that_cannot_be_sent_is_said_not_to_be_shown() {
        let now = Instant::now();
        let refused = json!({"type": "refused", "protocol": 2, "code": "not_linked", "message": "not connected"});
        type End = fn(&mut Browser, &[u8], Instant) -> Vec<Answer>;
        let ends: [End; 4] = [
            |browser, refused, now| browser.receive(1, refused, now),
            |browser, _, now| browser.unlink(1, now),
            |browser, _, now| browser.expire(now + OPEN_TIMEOUT + STOP_TIME),
            |browser, _, now| {
                browser.unreachable(&Way::Remote("desk".into()), Unreachable::Absent, now)
            },
        ];
        for end in ends {
            let (mut browser, _) = browser();
            hear_list(
                &mut browser,
                &list(&[desk(), listed("l1", "laptop", "Home")]),
                now,
            );
            // Two calls for one browser share a connection, and each is answered.
            for id in [1, 2] {
                let show = ToolRequest {
                    args: json!({"browser": "desk"}),
                    ..request(id, SHOW_BROWSER_TOOL)
                };
                assert!(browser.call(show, now).is_none());
            }
            assert_eq!(browser.look_afar(now), [Target::Browser("desk".into())]);
            browser.link(Way::Remote("desk".into()), 1, mpsc::unbounded_channel().0);
            let answers = end(&mut browser, &encoded(&refused), now);
            let codes: Vec<_> = answers.iter().map(code).collect();
            assert_eq!(codes, ["not_shown", "not_shown"]);
            assert!(!browser.has_calls() && !browser.holds(1));
        }
    }

    #[test]
    fn a_copy_of_the_browser_chosen_last_is_not_taken_for_it() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        let as_an_earlier_version_wrote_it = Identity {
            id: "work".to_owned(),
            computer: None,
            is_remote: false,
        };
        for chosen in [at("mini", "work"), as_an_earlier_version_wrote_it] {
            let (mut browser, _) = browser();
            browser.last = LastBrowser::load(Some(root.path()));
            browser.last.choose(&chosen).unwrap();
            hear_list(
                &mut browser,
                &list(&[
                    listed("home", "laptop", "home"),
                    listed("work", "studio", "work"),
                ]),
                now,
            );
            browser.expire(now + SETTLE_TIME);
            assert!(browser.look_afar(now).is_empty());
            assert_eq!(browser.data()["connection"], "choose");
            assert!(browser.browsers().iter().all(|one| !one.last_chosen));
            // The one here is the one that was chosen.
            let mut work = connect(&mut browser, 1, 1, "work", now);
            assert_eq!(sent(&mut work), [open()]);
        }
    }

    #[test]
    fn of_two_computers_with_two_profiles_each_only_the_chosen_browser_hears_anything() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        let (mut browser, _) = browser();
        browser.last = LastBrowser::load(Some(root.path()));
        hear_list(
            &mut browser,
            &list(&[
                listed("s2", "studio", "Work"),
                listed("l1", "laptop", "Home"),
                listed("s1", "studio", "Home"),
                listed("l2", "laptop", "Work"),
            ]),
            now,
        );
        browser.expire(now + SETTLE_TIME);
        let data = browser.data();
        assert_eq!(data["connection"], "choose");
        let labels: Vec<_> = browser
            .browsers()
            .into_iter()
            .map(|one| one.label)
            .collect();
        assert_eq!(
            labels,
            [
                "laptop · Chrome · Home",
                "laptop · Chrome · Work",
                "studio · Chrome · Home",
                "studio · Chrome · Work",
            ]
        );
        assert!(browser.look_afar(now).is_empty());

        // One shows its name without a session, and is let go.
        let show = ToolRequest {
            args: json!({"browser": "l2"}),
            ..request(1, SHOW_BROWSER_TOOL)
        };
        assert!(browser.call(show, now).is_none());
        assert!(browser.has_calls() && browser.next_look() <= now);
        assert_eq!(browser.look_afar(now), [Target::Browser("l2".into())]);
        let (outbound, mut shows) = mpsc::unbounded_channel();
        browser.link(Way::Remote("l2".into()), 1, outbound);
        // It is answered once the name is on its way.
        let answers = browser.receive(1, &said(&listed("l2", "laptop", "Work")), now);
        assert_eq!(
            answers,
            [(
                json!(1),
                Ok(json!({"shown": {"id": "l2", "label": "laptop · Chrome · Work"}}))
            )]
        );
        assert_eq!(
            sent(&mut shows),
            [
                json!({"type": "browser", "id": "l2"}),
                json!({"type": "show_name", "label": "laptop · Chrome · Work"})
            ]
        );
        assert!(!browser.holds(1));
        assert!(browser.look_afar(now).is_empty());

        let chosen = use_remote(2, "s1", "studio · Chrome · Home");
        assert!(browser.call(chosen, now).is_none());
        let mut queued = reach(&mut browser, 2, "s1", now);
        assert_eq!(sent(&mut queued), [open_afar()]);
        let answers = browser.receive(2, &hello(&[("read_page", false)]), now);
        assert_eq!(
            answers[0].1.clone().unwrap()["browser"],
            json!({"id": "s1", "label": "studio · Chrome · Home", "other_computer": true})
        );
        assert!(browser.look_afar(now).is_empty());

        // A Tick opened later looks for it there, before it takes one of this computer.
        let (mut later, _) = self::browser();
        later.last = LastBrowser::load(Some(root.path()));
        let mut work = connect(&mut later, 1, 1, "work", now);
        assert_eq!(later.look_afar(now), [Target::List]);
        later.expire(now + SETTLE_TIME);
        assert!(sent(&mut work).is_empty());
        hear_list(&mut later, &list(&[listed("s1", "studio", "Home")]), now);
        let mut queued = reach(&mut later, 2, "s1", now);
        assert_eq!(sent(&mut queued), [open_afar()]);
        assert!(sent(&mut work).is_empty());
    }

    #[test]
    fn the_only_local_browser_wins_in_either_order_when_the_last_choice_is_absent() {
        let now = Instant::now();
        for is_local_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (mut browser, _) = browser();
            browser.last = LastBrowser::load(Some(root.path()));
            browser.last.choose(&at("laptop", "home")).unwrap();
            let others = list(&[desk()]);
            if !is_local_first {
                hear_list(&mut browser, &others, now);
            }
            let mut work = connect(&mut browser, 1, 1, "work", now);
            if is_local_first {
                hear_list(&mut browser, &others, now);
            }
            browser.expire(now + SETTLE_TIME);
            assert_eq!(sent(&mut work), [open()]);
            assert!(browser.look_afar(now + SETTLE_TIME).is_empty());
        }
    }

    #[test]
    fn without_the_browser_chosen_last_on_another_computer_the_only_one_here_is_used() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        for hears_absence in [true, false] {
            let (mut browser, _) = browser();
            browser.last = LastBrowser::load(Some(root.path()));
            browser.last.choose(&at("studio", "desk")).unwrap();
            let mut work = connect(&mut browser, 1, 1, "work", now);
            assert_eq!(browser.next_deadline(), Some(now + LIST_TIME));
            if hears_absence {
                hear_list(&mut browser, &absent("unavailable"), now + SETTLE_TIME);
            } else {
                browser.expire(now + LIST_TIME);
            }
            assert_eq!(sent(&mut work), [open()]);
        }
    }

    #[test]
    fn a_browser_on_another_computer_that_leaves_is_waited_for_and_no_call_is_sent_twice() {
        let (mut browser, mut queued) = connected_afar();
        let now = Instant::now();
        let mut work = connect(&mut browser, 1, 2, "work", now);
        browser.call(request(10, "read_page"), now);
        browser.call(request(11, "computer"), now);
        assert_eq!(sent(&mut queued).len(), 2);
        // The Daemon answers for the browser that went, then closes the connection.
        let lost = |id: u64| {
            encoded(
                &json!({"type": "result", "id": id, "ok": false, "error": {"code": "outcome_unknown", "message": "the connection was lost"}}),
            )
        };
        let answers = browser.receive(1, &lost(1), now);
        assert_eq!(code(&answers[0]), "outcome_unknown");
        let answers = browser.receive(1, &lost(2), now);
        assert_eq!(code(&answers[0]), "outcome_unknown");
        let message = answers[0].1.clone().unwrap_err().message;
        assert!(message.contains("do not repeat it blindly"), "{message}");
        assert!(browser.unlink(1, now).is_empty());

        let data = browser.data();
        assert_eq!(data["connection"], "lost");
        assert_eq!(
            data["browser"],
            json!({"id": "desk", "label": "studio · Chrome · desk", "other_computer": true})
        );
        let others = data["browsers"].as_array().unwrap();
        assert_eq!(others.len(), 1);
        assert_eq!(others[0]["id"], "work");
        // The list still had it at that moment: it is not asked for again at once.
        assert!(browser.look_afar(now).is_empty());
        browser.receive(LIST, &list(&[]), now);
        browser.look(now + Duration::from_secs(60));
        assert!(browser.look_afar(now + Duration::from_secs(60)).is_empty());
        assert!(sent(&mut work).is_empty());

        // It is listed again: the session opens in it, and nothing else is sent.
        browser.receive(LIST, &list(&[desk()]), now);
        let mut again = reach(&mut browser, 3, "desk", now);
        assert_eq!(sent(&mut again), [open_afar()]);
        browser.receive(3, &hello(&[("read_page", false)]), now);
        assert!(browser.is_connected());
        assert!(sent(&mut again).is_empty() && sent(&mut work).is_empty());
    }

    /// The tools that take and bring a file, as the extension offers them on another computer.
    fn file_tools() -> Vec<u8> {
        let tool = |name: &str, properties: Value| {
            let required: Vec<_> = properties.as_object().unwrap().keys().cloned().collect();
            json!({
                "name": name, "description": "A tool.", "mutates": true,
                "input_schema": {"type": "object", "properties": properties, "required": required},
            })
        };
        encoded(&json!({
            "type": "hello", "extension_version": EXTENSION_VERSION,
            "catalog": [
                tool("upload_file", json!({"ref": {"type": "string"}, "paths": {"type": "array"}})),
                tool("fetch_download", json!({"download_id": {"type": "integer"}, "name": {"type": "string"}})),
            ],
        }))
    }

    fn with_args(id: u64, tool: &str, args: Value) -> ToolRequest {
        ToolRequest {
            args,
            ..request(id, tool)
        }
    }

    #[test]
    fn the_files_of_a_call_go_to_the_daemon_beside_its_arguments() {
        let (mut browser, mut queued) = connected_afar();
        let now = Instant::now();
        browser.receive(1, &file_tools(), now);
        let paths = json!(["/Users/ada/b.pdf", "/Users/ada/a.pdf"]);
        let upload = with_args(10, "upload_file", json!({"ref": "e7", "paths": paths}));
        assert!(browser.call(upload, now).is_none());
        let download = json!({"download_id": 31, "name": "r.pdf", "save_to": "/Users/ada/r.pdf"});
        let download = with_args(11, "fetch_download", download);
        assert!(browser.call(download, now).is_none());
        let mut calls = sent(&mut queued);
        for call in &mut calls {
            call.as_object_mut().unwrap().remove("deadline_ms");
        }
        assert_eq!(
            calls,
            [
                json!({"type": "call", "id": 1, "tool": "upload_file", "args": {"ref": "e7"}, "files": paths, "timeout_ms": 55000}),
                json!({"type": "call", "id": 2, "tool": "fetch_download", "args": {"download_id": 31, "name": "r.pdf"}, "save_to": "/Users/ada/r.pdf", "timeout_ms": 55000}),
            ]
        );
        let file = json!({"path": "/Users/ada/r.pdf", "size": 48213});
        let saved = json!({"type": "result", "id": 2, "ok": true, "result": "Sent.", "file": file});
        let answers = browser.receive(1, &encoded(&saved), now);
        assert_eq!(
            answers[0].1.clone().unwrap(),
            json!({"result": "Sent.", "file": file})
        );

        // Without a path that can be read, nothing is sent.
        for args in [
            json!({"download_id": 31, "name": "r.pdf"}),
            json!({"download_id": 31, "name": "r.pdf", "save_to": 7}),
        ] {
            let malformed = with_args(12, "fetch_download", args);
            let (_, refused) = browser.call(malformed, now).unwrap();
            assert_eq!(refused.unwrap_err().code, INVALID_PARAMS);
        }
        assert!(sent(&mut queued).is_empty());
    }

    #[test]
    fn a_call_whose_files_are_too_slow_is_stopped_and_its_answer_says_what_it_did() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.pdf");
        std::fs::write(&path, vec![0; 3 * 1024 * 1024 / 2]).unwrap();
        let upload = |id: u64| with_args(id, "upload_file", json!({"ref": "e7", "paths": [path]}));
        let failed = |code: &str, not_run: bool| {
            encoded(&json!({"type": "result", "id": 1, "ok": false, "error": {
                "code": code, "message": "Over.", "not_run": not_run,
            }}))
        };
        let now = Instant::now();
        let late = now + CALL_TIMEOUT;
        let started = || {
            let (mut browser, mut queued) = connected_afar();
            browser.receive(1, &file_tools(), now);
            assert!(browser.call(upload(10), now).is_none());
            sent(&mut queued);
            (browser, queued)
        };

        let (mut browser, mut queued) = started();
        browser.stop(now);
        assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
        let answers = browser.receive(1, &failed("stopped", true), now);
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(
            error.data,
            Some(json!({"code": "stopped", "not_run": true}))
        );
        assert!(error.message.contains("did nothing"));
        assert!(error.message.contains("ask the user how to go on"));
        assert!(!error.message.contains("again"));

        let (mut browser, _queued) = started();
        browser.stop(now);
        let answers = browser.receive(1, &failed("outcome_unknown", false), now);
        let message = &answers[0].1.as_ref().unwrap_err().message;
        assert!(message.contains("Over.") && message.contains("ask the user how to go on"));
        assert!(!message.contains("went away"));

        // The Daemon gave the files up before the call was sent.
        let (mut browser, _queued) = started();
        let answers = browser.receive(1, &failed("expired", true), now);
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(
            error.data,
            Some(json!({"code": "too_slow", "not_run": true}))
        );
        for part in ["report.pdf (1.5 MiB)", "55 seconds", "Nothing was done."] {
            assert!(error.message.contains(part), "{}", error.message);
        }

        // Nothing came: the call is stopped, and answered by what the Daemon says then.
        for (not_run, code) in [(true, "too_slow"), (false, "outcome_unknown")] {
            let (mut browser, mut queued) = started();
            assert!(browser.expire(late).is_empty());
            assert_eq!(sent(&mut queued), [json!({"type": "stop"})]);
            assert!(browser.expire(late).is_empty());
            assert!(sent(&mut queued).is_empty());
            let answers = browser.receive(1, &failed("stopped", not_run), late);
            let error = answers[0].1.clone().unwrap_err();
            assert_eq!(error.data.as_ref().unwrap()["code"], code);
            assert!(error.message.contains("1.5 MiB"), "{}", error.message);
        }

        // It says nothing: what the call did is unknown, still inside the host's 60 seconds.
        let (mut browser, _queued) = started();
        browser.expire(late);
        assert_eq!(browser.next_deadline(), Some(late + STOP_TIME));
        assert!(CALL_TIMEOUT + STOP_TIME < Duration::from_secs(60));
        let answers = browser.expire(late + STOP_TIME);
        assert_eq!(code(&answers[0]), "outcome_unknown");

        // Beside another call nothing is stopped, as that would end both.
        let (mut browser, mut queued) = started();
        let other = with_args(
            11,
            "fetch_download",
            json!({"download_id": 1, "name": "a", "save_to": "/a"}),
        );
        browser.call(other, now + STOP_TIME);
        sent(&mut queued);
        let answers = browser.expire(late);
        assert_eq!(answers.len(), 1);
        assert_eq!(code(&answers[0]), "outcome_unknown");
        let message = &answers[0].1.as_ref().unwrap_err().message;
        assert!(message.contains("timed out") && !message.contains("stopped"));
        assert!(sent(&mut queued).is_empty());
    }

    #[test]
    fn a_browser_on_this_computer_gets_the_paths_as_arguments() {
        let (mut browser, _, mut queued) = connected();
        let now = Instant::now();
        browser.receive(1, &file_tools(), now);
        let args = json!({"ref": "e7", "paths": ["/Users/ada/a.pdf"]});
        assert!(
            browser
                .call(with_args(10, "upload_file", args.clone()), now)
                .is_none()
        );
        let call = &sent(&mut queued)[0];
        assert_eq!(call["args"], args);
        assert!(call.get("files").is_none());
    }

    #[test]
    fn only_a_call_marked_as_not_run_is_said_to_have_done_nothing() {
        let (mut browser, _queued) = connected_afar();
        let now = Instant::now();
        browser.call(request(10, "computer"), now);
        browser.call(request(11, "computer"), now);
        let answer = |id: u64, error: Value| {
            encoded(&json!({"type": "result", "id": id, "ok": false, "error": error}))
        };
        let not_run =
            json!({"code": "not_linked", "message": "The browser is gone.", "not_run": true});
        let answers = browser.receive(1, &answer(1, not_run), now);
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(
            error.data,
            Some(json!({"code": "not_linked", "not_run": true}))
        );
        assert!(error.message.ends_with("it can be made again."));
        // The code alone says nothing of it.
        let bare = json!({"code": "not_linked", "message": "The browser is gone."});
        let answers = browser.receive(1, &answer(2, bare), now);
        let error = answers[0].1.clone().unwrap_err();
        assert_eq!(error.data, Some(json!({"code": "not_linked"})));
        assert_eq!(error.message, "The browser is gone.");
    }

    #[test]
    fn a_browser_the_daemon_does_not_have_any_more_is_waited_for_like_one_that_went() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        hear_list(
            &mut browser,
            &list(&[desk(), listed("l1", "laptop", "Home")]),
            now,
        );
        let chosen = use_remote(1, "desk", "studio · Chrome · desk");
        assert!(browser.call(chosen, now).is_none());
        let (outbound, _queued) = mpsc::unbounded_channel();
        browser.link(Way::Remote("desk".into()), 1, outbound);
        let refused = encoded(
            &json!({"type": "refused", "protocol": 2, "code": "not_linked", "message": "not connected"}),
        );
        let answers = browser.receive(1, &refused, now);
        assert_eq!(code(&answers[0]), "disconnected");
        assert_eq!(browser.data()["connection"], "lost");
        assert!(!browser.holds(1));
        // While the list still has it, it is tried again after a while.
        browser.look(now);
        assert!(browser.look_afar(now).is_empty());
        let later = now + REFUSED_RETRY;
        browser.look(later);
        let mut queued = reach(&mut browser, 2, "desk", later);
        assert_eq!(sent(&mut queued), [open_afar()]);
    }

    #[test]
    fn a_daemon_that_restarts_is_found_again_and_the_session_goes_on() {
        let (mut browser, _queued) = connected_afar();
        let now = Instant::now();
        // It closes the browser's connection first, then the list's.
        browser.unlink(1, now);
        browser.unlink(LIST, now);
        assert_eq!(browser.data()["connection"], "lost");
        assert!(browser.data().get("other_computers").is_none());
        let soon = now + Duration::from_secs(1);
        browser.look(soon);
        assert_eq!(browser.look_afar(soon), [Target::List]);
        browser.list_unreachable(&Unreachable::Absent, soon);
        let later = soon + Duration::from_secs(2);
        browser.look(later);
        assert_eq!(browser.look_afar(later), [Target::List]);
        hear_list(&mut browser, &absent("connecting"), later);
        assert_eq!(browser.data()["connection"], "lost");
        browser.receive(LIST, &list(&[desk()]), later);
        let mut again = reach(&mut browser, 2, "desk", later);
        assert_eq!(sent(&mut again), [open_afar()]);
    }

    /// A Tick whose user chose no browser yet, with Chrome's manifest as `status` says.
    fn registered(status: registration::Status) -> Browser {
        registered_after(status, LastBrowser::default())
    }

    fn registered_after(status: registration::Status, last: LastBrowser) -> Browser {
        let chrome = registration::Entry {
            browser: "Google Chrome",
            manifest: PathBuf::from("/c/ai.tickloop.browser.json"),
            status,
        };
        opened_with(vec![chrome], last).0
    }

    /// The browser `work` of this computer as its account lists it, before its extension knows what
    /// the computer is called.
    fn work_afar() -> Value {
        let mut work = listed("work", "mini", "work");
        work.as_object_mut().unwrap().remove("computer");
        work
    }

    #[test]
    fn after_the_first_registration_the_browser_of_this_computer_is_waited_for() {
        for status in [
            registration::Status::Written,
            registration::Status::Replaced {
                previous_path: Some("/old/tick-browser".into()),
            },
        ] {
            let mut browser = registered(status);
            let now = Instant::now();
            hear_list(&mut browser, &list(&[work_afar()]), now);
            for waited in [Duration::ZERO, SETTLE_TIME, Duration::from_secs(8)] {
                browser.expire(now + waited);
                assert!(browser.look_afar(now + waited).is_empty());
                let data = browser.data();
                assert_eq!(data["connection"], "waiting", "{waited:?}");
                assert_eq!(data["just_registered"], true);
                let hint = data["hint"].as_str().unwrap();
                assert!(hint.starts_with(JUST_REGISTERED_NOTE), "{hint}");
            }

            // It joins at the extension's next try, and is taken as soon as ever.
            let joined = now + Duration::from_secs(9);
            let mut work = connect(&mut browser, 1, 1, "work", joined);
            assert_eq!(browser.data()["connection"], "connecting");
            assert_eq!(browser.next_deadline(), Some(joined + SETTLE_TIME));
            browser.expire(joined + SETTLE_TIME);
            assert_eq!(sent(&mut work), [open()]);
            browser.receive(1, &hello(&[("read_page", false)]), joined + SETTLE_TIME);
            let data = browser.data();
            assert_eq!(data["connection"], "connected");
            assert_eq!(
                data["browser"],
                json!({"id": "work", "label": "mini · Chrome · work"})
            );
        }
    }

    #[test]
    fn without_a_browser_of_this_computer_those_elsewhere_are_offered_after_the_wait() {
        let mut browser = registered(registration::Status::Written);
        let now = Instant::now();
        hear_list(&mut browser, &list(&[unnamed_desk()]), now);
        let due = browser.next_deadline().expect("the wait has an end");
        assert!(due > now + LOCAL_JOIN_TIME - Duration::from_secs(1));
        assert!(due <= now + LOCAL_JOIN_TIME);
        browser.expire(due - Duration::from_millis(1));
        assert_eq!(browser.data()["connection"], "waiting");
        browser.expire(due);
        let data = browser.data();
        assert_eq!(data["connection"], "choose");
        assert_eq!(data["browsers"][0]["label"], UNNAMED_DESK);

        // The only one of a named computer is taken then.
        let mut browser = registered(registration::Status::Written);
        hear_list(&mut browser, &list(&[desk()]), Instant::now());
        let due = browser.next_deadline().unwrap();
        browser.expire(due - Duration::from_millis(1));
        assert_eq!(browser.connection(), Connection::Waiting);
        browser.expire(due);
        assert_eq!(browser.connection(), Connection::Connecting);
        assert!(browser.is_remote());
    }

    #[test]
    fn a_first_registration_is_told_only_while_a_browser_elsewhere_is_held_back() {
        // Without one the state is that of any wait, with how to install the extension.
        let mut browser = registered(registration::Status::Written);
        let now = Instant::now();
        let plain = browser.data();
        assert_eq!(plain["connection"], "waiting");
        assert_eq!(plain["hint"], hint(browser.setup()));
        assert!(plain.get("just_registered").is_none());
        hear_list(&mut browser, &absent("connecting"), now);
        assert_eq!(browser.data(), plain);
        browser.receive(LIST, &list(&[]), now);
        assert!(browser.data().get("just_registered").is_none());
        assert_eq!(browser.data()["hint"], plain["hint"]);

        // The list has one a moment later.
        let later = now + Duration::from_secs(3);
        browser.receive(LIST, &list(&[unnamed_desk()]), later);
        let data = browser.data();
        assert_eq!(data["connection"], "waiting");
        assert_eq!(data["just_registered"], true);
        browser.expire(now + LOCAL_JOIN_TIME);
        assert_eq!(browser.data()["connection"], "choose");

        // One of this computer ends the plain wait as ever.
        let mut browser = registered(registration::Status::Written);
        let mut work = connect(&mut browser, 1, 1, "work", now);
        browser.expire(now + SETTLE_TIME);
        assert_eq!(sent(&mut work), [open()]);
    }

    #[test]
    fn a_browser_elsewhere_that_was_chosen_last_is_taken_at_once_after_a_registration() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        let mut last = LastBrowser::load(Some(root.path()));
        last.choose(&at("studio", "desk")).unwrap();
        let moved = registration::Status::Replaced {
            previous_path: Some("/old/tick-browser".into()),
        };
        let mut browser = registered_after(moved, last);
        hear_list(&mut browser, &list(&[desk()]), now);
        let mut queued = reach(&mut browser, 1, "desk", now);
        assert_eq!(sent(&mut queued), [open_afar()]);
    }

    #[test]
    fn a_host_registered_before_makes_no_browser_elsewhere_wait() {
        for status in [
            registration::Status::Current,
            registration::Status::Failed {
                error: "read-only".into(),
            },
        ] {
            let mut browser = registered(status);
            assert!(browser.data().get("just_registered").is_none());
            let now = Instant::now();
            hear_list(&mut browser, &list(&[unnamed_desk()]), now);
            assert_eq!(browser.next_deadline(), Some(now + SETTLE_TIME));
            browser.expire(now + SETTLE_TIME);
            assert_eq!(browser.data()["connection"], "choose");
        }
    }

    #[test]
    fn the_agent_gets_the_browsers_elsewhere_at_once_when_it_asks_for_them() {
        let mut browser = registered(registration::Status::Written);
        let now = Instant::now();
        hear_list(&mut browser, &list(&[unnamed_desk()]), now);
        // Asking which there are says that one of this computer comes first.
        let (_, answer) = browser.call(request(1, BROWSERS_TOOL), now).unwrap();
        assert_eq!(
            answer.unwrap(),
            json!({"browsers": [], "other_computers": LOCAL_FIRST_NOTE})
        );
        assert_eq!(browser.data()["connection"], "waiting");

        let (_, answer) = browser.call(ask_for_others(2), now).unwrap();
        let answer = answer.unwrap();
        assert_eq!(answer["browsers"][0]["label"], UNNAMED_DESK);
        assert!(answer.get("other_computers").is_none());
        let choice = use_remote(3, "desk", UNNAMED_DESK);
        assert!(browser.call(choice, now).is_none());
        let mut queued = reach(&mut browser, 1, "desk", now);
        assert_eq!(sent(&mut queued), [open_afar()]);
    }

    #[test]
    fn why_there_is_none_on_another_computer_is_told_only_when_it_matters() {
        for reason in [
            "signed_out",
            "sign_in_again",
            "not_offered",
            "taken_over",
            "unavailable",
        ] {
            let now = Instant::now();
            let (mut browser, _) = browser();
            hear_list(&mut browser, &absent(reason), now);
            // No browser on this computer serves.
            let waiting = browser.data();
            assert_eq!(waiting["connection"], "waiting");
            assert!(waiting["other_computers"].is_string(), "{reason}");

            // One does, and the user hears nothing of it unless they ask.
            let _work = opening(&mut browser, 1);
            browser.receive(1, &hello(&[("read_page", false)]), now);
            assert!(browser.data().get("other_computers").is_none());
            let (_, answer) = browser.call(request(1, BROWSERS_TOOL), now).unwrap();
            assert!(answer.unwrap().get("other_computers").is_none());
            if reason != "taken_over" {
                let (_, answer) = browser.call(ask_for_others(2), now).unwrap();
                let answer = answer.unwrap();
                assert_eq!(answer["other_computers"], waiting["other_computers"]);
                assert_eq!(answer["browsers"][0]["id"], "work");
            }
        }
        // Nothing is wrong with a Daemon of before the list, or none, as long as nobody asks.
        let now = Instant::now();
        let (mut browser, _) = browser();
        browser.list_unreachable(&Unreachable::Absent, now);
        assert!(browser.data().get("other_computers").is_none());
        assert!(browser.call(ask_for_others(1), now).is_none());
        let answers = browser.list_unreachable(&Unreachable::Absent, now);
        let answer = answers[0].1.clone().unwrap();
        let note = answer["other_computers"].as_str().unwrap();
        assert!(note.contains("earlier version"), "{note}");
        let mut malformed = ask_for_others(2);
        malformed.args = json!({"other_computers": "yes"});
        let (_, answer) = browser.call(malformed, now).unwrap();
        assert_eq!(answer.unwrap_err().code, INVALID_PARAMS);
    }

    #[test]
    fn a_link_taken_over_is_taken_back_only_when_the_user_wants_it() {
        let now = Instant::now();
        let (mut browser, _) = browser();
        hear_list(&mut browser, &absent("taken_over"), now);
        let later = now + Duration::from_secs(3600);
        assert!(browser.look_afar(later).is_empty());
        // Asking what there is does not take it from the other.
        assert!(browser.call(request(1, BROWSERS_TOOL), later).is_some());
        assert!(browser.look_afar(later).is_empty());
        browser.unlink(LIST, later);
        assert!(browser.look_afar(later + LONG_WAIT).is_empty());

        assert!(browser.call(ask_for_others(2), later).is_none());
        assert_eq!(browser.look_afar(later), [Target::List]);
        let answers = hear_list(&mut browser, &list(&[desk()]), later);
        assert_eq!(answers[0].1.clone().unwrap()["browsers"][0]["id"], "desk");
    }

    #[test]
    fn a_question_for_the_browsers_is_answered_also_when_the_service_is_slow() {
        let (mut browser, _, _queued) = connected();
        let now = Instant::now();
        assert!(browser.call(ask_for_others(1), now).is_none());
        hear_list(&mut browser, &absent("connecting"), now);
        // A choice need not wait for it.
        assert!(browser.call(choose(2, "work"), now).is_some());
        assert_eq!(browser.next_deadline(), Some(now + LIST_TIME));
        let answers = browser.expire(now + LIST_TIME);
        let answer = answers[0].1.clone().unwrap();
        assert_eq!(answer["browsers"][0]["id"], "work");
        let note = answer["other_computers"].as_str().unwrap();
        assert!(note.contains("again in a moment"), "{note}");
        assert!(!browser.has_calls());
    }

    #[test]
    fn an_extension_with_another_account_works_and_both_accounts_are_named() {
        let now = Instant::now();
        let with_account = |account: Value| {
            let (mut browser, _) = browser();
            let (outbound, queued) = mpsc::unbounded_channel();
            browser.link(Way::Local(1), 1, outbound);
            let who = json!({"type": "browser", "id": "work", "product": "Chrome", "extension_version": EXTENSION_VERSION, "account": account});
            browser.receive(1, &encoded(&who), now);
            browser.expire(now + SETTLE_TIME);
            browser.receive(1, &hello(&[("read_page", false)]), now);
            assert!(browser.is_connected());
            (browser, queued)
        };
        let (mut other, _queued) = with_account(json!({"id": "u_2", "name": "Bob"}));
        assert!(other.data().get("different_accounts").is_none());
        assert_eq!(other.look_afar(now), [Target::List]);
        hear_list(&mut other, &list(&[]), now);
        // Once compared, the list is let go and the note stays.
        assert!(other.look_afar(now).is_empty());
        assert!(!other.holds(LIST));
        let data = other.data();
        assert_eq!(data["connection"], "connected");
        let note = data["different_accounts"].as_str().unwrap();
        assert!(note.contains("Bob") && note.contains("Ada"), "{note}");
        assert!(other.look_afar(now + LONG_WAIT).is_empty());

        // The same account, or a computer that is not signed in, is no matter.
        for message in [list(&[]), absent("signed_out")] {
            let (mut same, _queued) = with_account(json!({"id": "u_1", "name": "Ada"}));
            assert_eq!(same.look_afar(now), [Target::List]);
            hear_list(&mut same, &message, now);
            assert!(same.look_afar(now).is_empty());
            assert!(same.data().get("different_accounts").is_none());
        }
        // While this computer's account cannot be read, nothing was compared: it is asked for on.
        for reason in ["unavailable", "sign_in_again"] {
            let (mut other, _queued) = with_account(json!({"id": "u_2", "name": "Bob"}));
            assert_eq!(other.look_afar(now), [Target::List]);
            hear_list(&mut other, &absent(reason), now);
            assert!(other.look_afar(now).is_empty());
            assert!(other.holds(LIST), "{reason}");
            assert!(other.data().get("different_accounts").is_none());
            other.receive(LIST, &list(&[]), now);
            assert!(other.look_afar(now).is_empty());
            assert!(!other.holds(LIST), "{reason}");
            assert!(other.data()["different_accounts"].is_string(), "{reason}");
        }
        let (mut unserved, _queued) = with_account(json!({"id": "u_2", "name": "Bob"}));
        assert_eq!(unserved.look_afar(now), [Target::List]);
        unserved.list_unreachable(&Unreachable::Absent, now);
        assert!(unserved.look_afar(now).is_empty());
        assert_eq!(
            unserved.look_afar(now + remote::FIRST_PAUSE),
            [Target::List]
        );
        let (mut signed_out, _queued) = with_account(Value::Null);
        assert!(signed_out.look_afar(now).is_empty());
    }
}
