//! The browsers on the other computers of the user's Tickloop account, as Tickloop's Daemon on this
//! computer lists them over its local socket. The Daemon is linked to the account's service only
//! while a Tick holds the list connection, so the Tick holds one, and only while it has a use for
//! these browsers: `Browser::wants_list` in `tick.rs` decides that.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::{sync::mpsc, time::Instant};

use crate::relay::{self, Account, BrowserInfo, Identity};

/// How long a question waits for the list: the service is asked over the network first.
pub const LIST_TIME: Duration = Duration::from_secs(5);
/// How long the list is kept after the Agent asked for the browsers: the user may take a while to
/// choose one.
const ASKED_TIME: Duration = Duration::from_secs(10 * 60);
/// The pause before the list connection is tried again, doubled each time up to the longest.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// The most browsers kept of a list, so that the state stays small. An account has fewer.
const MAX_BROWSERS: usize = 32;
/// What a browser's computer is called when the list does not name it.
const UNNAMED_COMPUTER: &str = "another computer";

/// What people call `browser`, one on another computer.
pub fn label(browser: &BrowserInfo) -> String {
    match browser.computer {
        Some(_) => browser.label(),
        None => format!("{UNNAMED_COMPUTER} · {}", browser.label()),
    }
}

/// Why no browser on another computer can be used now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absence {
    /// Nothing certain was heard yet.
    Connecting,
    /// No Daemon serves the list: none runs, or one of before the list.
    NotServed,
    /// The Daemon and this program cannot check each other.
    Unchecked,
    SignedOut,
    /// The sign-in does not reach the browsers; a new one does.
    SignInAgain,
    NotOffered,
    /// Another Daemon with the same sign-in took the link.
    TakenOver,
    /// The service cannot be reached now; the Daemon goes on trying.
    Unavailable,
}

impl Absence {
    fn from_reason(reason: &str) -> Self {
        match reason {
            "connecting" => Self::Connecting,
            "signed_out" => Self::SignedOut,
            "sign_in_again" => Self::SignInAgain,
            "not_offered" => Self::NotOffered,
            "taken_over" => Self::TakenOver,
            // A reason of a later Daemon says no more than that there are none now.
            _ => Self::Unavailable,
        }
    }

    /// What the Agent is told.
    fn note(self) -> &'static str {
        match self {
            Self::Connecting => {
                "Browsers on other computers are still being looked for; call browsers again in a moment."
            }
            Self::NotServed => {
                "Browsers on other computers are not available: Tickloop's background service on this computer is not running, or is of an earlier version. Updating or restarting Tickloop brings them."
            }
            Self::Unchecked => {
                "Browsers on other computers are not available: this Tick and Tickloop's background service cannot check each other, most likely because one was updated while it ran. Close this Tick and open it again."
            }
            Self::SignedOut => {
                "A browser on another computer can be used once the user signs in to Tickloop here with /login, and in the Tickloop extension there with the same account."
            }
            Self::SignInAgain => {
                "A browser on another computer can be used once the user signs in again here with /login: the sign-in of now does not reach them."
            }
            Self::NotOffered => {
                "The service of the user's Tickloop account does not offer browsers on other computers."
            }
            Self::TakenOver => {
                "Another Tickloop with the same sign-in uses the browsers on other computers now. This one does not take them back by itself; when the user wants them here, call browsers with other_computers true."
            }
            Self::Unavailable => {
                "Browsers on other computers cannot be reached now, as Tickloop's service does not answer. It is tried again by itself."
            }
        }
    }
}

enum View {
    Absent(Absence),
    Present(Vec<BrowserInfo>),
}

/// The connection that lists the browsers.
struct ListConnection {
    generation: u64,
    /// Held, as dropping it closes the connection.
    _outbound: mpsc::UnboundedSender<Vec<u8>>,
}

pub struct RemoteBrowsers {
    connection: Option<ListConnection>,
    view: View,
    /// The account this computer is signed in to, as last heard.
    account: Option<Account>,
    /// When the connection may be tried again; at once without it.
    retry_at: Option<Instant>,
    pause: Duration,
    asked_until: Option<Instant>,
}

impl RemoteBrowsers {
    pub fn new() -> Self {
        Self {
            connection: None,
            view: View::Absent(Absence::Connecting),
            account: None,
            retry_at: None,
            pause: FIRST_PAUSE,
            asked_until: None,
        }
    }

    /// The Agent asks at `now` which browsers there are. `takes_back`: the question is for those on
    /// other computers, so a link that another Daemon took is taken back, which only a new
    /// connection does.
    pub fn ask(&mut self, now: Instant, takes_back: bool) {
        self.keep_for_choice(now);
        let was_taken = self.absence() == Some(Absence::TakenOver);
        if (was_taken && takes_back) || (!was_taken && self.connection.is_none()) {
            self.start_over();
        }
    }

    /// The user is about to choose: the list is kept for a while after `now`.
    pub fn keep_for_choice(&mut self, now: Instant) {
        self.asked_until = Some(now + ASKED_TIME);
    }

    pub fn is_kept_for_choice(&self, now: Instant) -> bool {
        self.asked_until.is_some_and(|until| now < until)
    }

    /// Whether the list connection is to be made at `now`, once there is a use for it. Never by
    /// itself after another Daemon took the link: two would take it from each other for ever.
    pub fn is_due(&self, now: Instant) -> bool {
        self.connection.is_none()
            && self.retry_at.is_none_or(|at| now >= at)
            && self.absence() != Some(Absence::TakenOver)
    }

    pub fn open(&mut self, generation: u64, outbound: mpsc::UnboundedSender<Vec<u8>>) {
        self.connection = Some(ListConnection {
            generation,
            _outbound: outbound,
        });
        self.view = View::Absent(Absence::Connecting);
    }

    /// The connection could not be made at `now`, for `absence`.
    pub fn unreachable(&mut self, absence: Absence, now: Instant) {
        self.view = View::Absent(absence);
        self.pause_from(now);
    }

    /// The connection ended at `now`, as when the Daemon restarts.
    pub fn ended(&mut self, now: Instant) {
        self.connection = None;
        if !matches!(
            self.view,
            View::Absent(Absence::TakenOver | Absence::Unchecked)
        ) {
            self.view = View::Absent(Absence::Connecting);
        }
        self.pause_from(now);
    }

    /// Lets the list go, while there is no use for it.
    pub fn close(&mut self) {
        if self.absence() == Some(Absence::TakenOver) {
            self.connection = None;
        } else if self.connection.is_some() {
            self.start_over();
        }
    }

    fn start_over(&mut self) {
        self.connection = None;
        self.view = View::Absent(Absence::Connecting);
        self.retry_at = None;
        self.pause = FIRST_PAUSE;
    }

    fn pause_from(&mut self, now: Instant) {
        self.retry_at = Some(now + self.pause);
        self.pause = (self.pause * 2).min(LONGEST_PAUSE);
    }

    /// Takes a message of the list connection, and returns the browsers that were not listed
    /// before. What cannot be read is ignored.
    pub fn hear(&mut self, message: &[u8]) -> Vec<Identity> {
        let Some((kind, object)) = relay::typed(message) else {
            return Vec::new();
        };
        match kind.as_str() {
            "browsers" => self.take(object),
            "refused" => {
                self.view = View::Absent(Absence::Unchecked);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn take(&mut self, list: Map<String, Value>) -> Vec<Identity> {
        #[derive(Deserialize)]
        struct List {
            #[serde(default)]
            account: Option<Account>,
            #[serde(default)]
            reason: Option<String>,
            browsers: Vec<Value>,
        }
        let Ok(list) = serde_json::from_value::<List>(Value::Object(list)) else {
            return Vec::new();
        };
        if let Some(reason) = list.reason {
            let absence = Absence::from_reason(&reason);
            if absence != Absence::Connecting {
                self.pause = FIRST_PAUSE;
            }
            if matches!(absence, Absence::SignedOut | Absence::SignInAgain) {
                self.account = None;
            }
            self.view = View::Absent(absence);
            return Vec::new();
        }
        self.pause = FIRST_PAUSE;
        self.account = list.account.and_then(Account::checked);
        let mut listed: Vec<BrowserInfo> = list
            .browsers
            .into_iter()
            .filter_map(|browser| serde_json::from_value::<BrowserInfo>(browser).ok())
            .filter_map(BrowserInfo::checked)
            .collect();
        // No order is promised, and the user reads the list more than once. Those that name their
        // computer come first, so that one is kept rather than an entry of it without the name.
        listed.sort_by_cached_key(|browser| {
            (
                browser.computer.is_none(),
                label(browser),
                browser.id.clone(),
            )
        });
        let mut browsers: Vec<BrowserInfo> = Vec::new();
        for browser in listed {
            if !has(&browsers, &browser.identity()) {
                browsers.push(browser);
            }
        }
        browsers.truncate(MAX_BROWSERS);
        let appeared = browsers
            .iter()
            .map(BrowserInfo::identity)
            .filter(|browser| !has(self.browsers(), browser))
            .collect();
        self.view = View::Present(browsers);
        appeared
    }

    /// Whether `generation` is the list connection's.
    pub fn holds(&self, generation: u64) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.generation == generation)
    }

    pub fn is_open(&self) -> bool {
        self.connection.is_some()
    }

    /// Whether it is known which browsers there are, or why there are none.
    pub fn has_answered(&self) -> bool {
        self.absence() != Some(Absence::Connecting)
    }

    pub fn browsers(&self) -> &[BrowserInfo] {
        match &self.view {
            View::Present(browsers) => browsers,
            View::Absent(_) => &[],
        }
    }

    pub fn absence(&self) -> Option<Absence> {
        match self.view {
            View::Absent(absence) => Some(absence),
            View::Present(_) => None,
        }
    }

    pub fn account(&self) -> Option<&Account> {
        self.account.as_ref()
    }

    /// What the Agent is told when there is no browser on another computer to use.
    pub fn note(&self) -> Option<String> {
        match &self.view {
            View::Absent(absence) => Some(absence.note().to_owned()),
            View::Present(browsers) if browsers.is_empty() => Some(format!(
                "No browser on another computer is connected. It has to be open there, with the Tickloop extension signed in to the account of this computer{}.",
                self.account
                    .as_ref()
                    .map(|account| format!(", {}", account.called()))
                    .unwrap_or_default()
            )),
            View::Present(_) => None,
        }
    }
}

fn has(browsers: &[BrowserInfo], wanted: &Identity) -> bool {
    browsers
        .iter()
        .any(|browser| browser.identity().is_same(wanted))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn opened(now: Instant) -> RemoteBrowsers {
        let mut remote = RemoteBrowsers::new();
        assert!(remote.is_due(now));
        remote.open(1, mpsc::unbounded_channel().0);
        remote
    }

    /// The ids of the browsers that `message` lists anew.
    fn hear(remote: &mut RemoteBrowsers, message: &Value) -> Vec<String> {
        remote
            .hear(&serde_json::to_vec(message).unwrap())
            .into_iter()
            .map(|browser| browser.id)
            .collect()
    }

    fn absent(reason: &str) -> Value {
        json!({"type": "browsers", "reason": reason, "browsers": []})
    }

    #[test]
    fn every_reason_is_told_in_words_that_say_what_to_do() {
        let now = Instant::now();
        for (reason, absence, part) in [
            ("connecting", Absence::Connecting, "again in a moment"),
            (
                "signed_out",
                Absence::SignedOut,
                "signs in to Tickloop here with /login",
            ),
            (
                "sign_in_again",
                Absence::SignInAgain,
                "signs in again here with /login",
            ),
            ("not_offered", Absence::NotOffered, "does not offer"),
            ("taken_over", Absence::TakenOver, "other_computers true"),
            ("unavailable", Absence::Unavailable, "tried again by itself"),
            (
                "of_a_later_daemon",
                Absence::Unavailable,
                "tried again by itself",
            ),
        ] {
            let mut remote = opened(now);
            assert!(hear(&mut remote, &absent(reason)).is_empty());
            assert_eq!(remote.absence(), Some(absence), "{reason}");
            let note = remote.note().unwrap();
            assert!(note.contains(part), "{reason}: {note}");
            assert!(remote.browsers().is_empty());
        }

        let mut remote = RemoteBrowsers::new();
        remote.unreachable(Absence::NotServed, now);
        assert!(remote.note().unwrap().contains("background service"));
        let mut remote = opened(now);
        hear(
            &mut remote,
            &json!({"type": "refused", "protocol": 2, "code": "peer", "message": "no"}),
        );
        remote.ended(now);
        assert_eq!(remote.absence(), Some(Absence::Unchecked));
        assert!(remote.note().unwrap().contains("Close this Tick"));
    }

    #[test]
    fn a_list_names_the_computers_and_says_which_browsers_are_new() {
        let now = Instant::now();
        let mut remote = opened(now);
        let browser = |id: &str, computer: Value| json!({"id": id, "name": "Work", "product": "Chrome", "computer": computer, "extension_version": "0.3.0"});
        let list = |browsers: Value| json!({"type": "browsers", "account": {"id": "u_1", "name": "Ada"}, "browsers": browsers});
        let appeared = hear(
            &mut remote,
            &list(json!([
                browser("b2", json!("studio")),
                browser("b1", Value::Null),
                browser(" ", json!("studio")),
                {"name": "no id"},
            ])),
        );
        assert_eq!(appeared, ["b2", "b1"]);
        let labels: Vec<_> = remote.browsers().iter().map(label).collect();
        assert_eq!(
            labels,
            ["studio · Chrome · Work", "another computer · Chrome · Work"]
        );
        assert_eq!(remote.account().unwrap().called(), "Ada");
        assert_eq!(remote.note(), None);

        let appeared = hear(
            &mut remote,
            &list(json!([
                browser("b2", json!("studio")),
                browser("b3", json!("studio"))
            ])),
        );
        assert_eq!(appeared, ["b3"]);
        assert!(hear(&mut remote, &list(json!([]))).is_empty());
        assert!(remote.note().unwrap().ends_with("this computer, Ada."));
        // What cannot be read changes nothing.
        for ignored in [
            json!([1]),
            json!({"type": "browsers"}),
            json!({"type": "later"}),
        ] {
            assert!(hear(&mut remote, &ignored).is_empty());
        }
        assert_eq!(remote.absence(), None);
    }

    #[test]
    fn a_connection_that_ends_is_tried_again_after_a_growing_pause() {
        let mut now = Instant::now();
        let mut remote = opened(now);
        hear(&mut remote, &absent("unavailable"));
        remote.ended(now);
        assert_eq!(remote.absence(), Some(Absence::Connecting));
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            let pause = Duration::from_secs(seconds);
            assert!(!remote.is_due(now + pause - Duration::from_millis(1)));
            now += pause;
            assert!(remote.is_due(now), "{seconds}");
            remote.unreachable(Absence::NotServed, now);
        }
        // A question does not wait for the pause.
        remote.ask(now, false);
        assert!(remote.is_due(now));
        assert!(!remote.has_answered());
    }

    #[test]
    fn a_link_another_daemon_took_is_taken_back_only_when_asked_for() {
        let now = Instant::now();
        let mut remote = opened(now);
        hear(&mut remote, &absent("taken_over"));
        assert!(remote.holds(1));
        let later = now + Duration::from_secs(3600);
        // Neither after the connection ended or was let go, nor by a question for this computer's.
        remote.ended(now);
        assert!(!remote.is_due(later));
        remote.close();
        remote.ask(later, false);
        assert!(!remote.is_due(later));
        assert_eq!(remote.absence(), Some(Absence::TakenOver));

        remote.ask(later, true);
        assert!(remote.is_due(later));
        assert_eq!(remote.absence(), Some(Absence::Connecting));
    }
}
